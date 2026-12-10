//! Durable settlement intent, reservations, and the mined → finalized lifecycle.

use std::collections::BTreeMap;

use alloy::{
    consensus::{Transaction as _, TxEnvelope},
    eips::Decodable2718,
    sol_types::SolValue,
};
use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256, keccak256};
use book_types::{ConditionId, Plan};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, QueryBuilder, Row, Transaction, types::Json};

use super::{
    OrderBookStorage, OrderRecord, Page, SettlementConflict, StorageError, StoredOrder,
    TradeFilter,
    pg::{self, ORDER_COLUMNS, bound, clock, decode_error, parse_amount, unsigned},
};
use crate::types::rpc::{OrderStatus, OrderType};

/// Persisted settlement lifecycle. Pending includes signed but not yet broadcast transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementStatus {
    /// No receipt has been observed; the exact bytes are rebroadcast until one appears.
    Pending,
    /// No receipt has been observed and the current envelope is a fee-bumped replacement of
    /// the committed bytes (same calldata and nonce). Unmined, like `pending`.
    Retrying,
    /// A receipt was observed at `latest` but is not yet finalized and may still reorg.
    Mined,
    /// A finalized successful receipt was verified and fills were applied.
    Confirmed,
    /// Reservations were released: either a finalized reverted receipt was verified, or the
    /// nonce was consumed by another finalized transaction and this one can never be included.
    Reverted,
}

impl SettlementStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Retrying => "retrying",
            Self::Mined => "mined",
            Self::Confirmed => "confirmed",
            Self::Reverted => "reverted",
        }
    }

    /// Parse a stored `settlements.status` column value.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "retrying" => Self::Retrying,
            "mined" => Self::Mined,
            "confirmed" => Self::Confirmed,
            "reverted" => Self::Reverted,
            _ => return None,
        })
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Confirmed | Self::Reverted)
    }

    /// Whether no receipt has been observed: `pending` or `retrying`. Unmined settlements
    /// occupy the admission pipeline and are rebroadcast by the recovery worker.
    pub fn is_unmined(self) -> bool {
        matches!(self, Self::Pending | Self::Retrying)
    }

    /// The unmined status for an envelope at `attempt`: the committed bytes are `pending`,
    /// any replacement is `retrying`.
    fn unmined_for(attempt: u32) -> Self {
        if attempt == 0 { Self::Pending } else { Self::Retrying }
    }
}

/// SQL list of the unmined statuses, for `status IN (...)` predicates.
const UNMINED: &str = "'pending', 'retrying'";
/// SQL list of the unresolved statuses (unmined or mined), for `status IN (...)` predicates.
const UNRESOLVED: &str = "'pending', 'retrying', 'mined'";

/// Counts of unresolved settlements for `orderbook_health`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedSummary {
    /// Settlements committed whose original envelope has no observed receipt (`pending`).
    pub pending: u64,
    /// Settlements whose current envelope is a fee-bumped replacement without an observed
    /// receipt (`retrying`).
    pub retrying: u64,
    /// Settlements with an unfinalized receipt.
    pub mined: u64,
    /// `committed_at` of the oldest unmined (`pending` or `retrying`) settlement, if any.
    pub oldest_pending_committed_at: Option<u64>,
}

/// EIP-1559 fee parameters and gas limit of one signed envelope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlementFees {
    /// `maxFeePerGas` in wei.
    pub max_fee_per_gas: u128,
    /// `maxPriorityFeePerGas` in wei.
    pub max_priority_fee_per_gas: u128,
    /// Gas limit of the envelope.
    pub gas_limit: u64,
}

impl SettlementFees {
    /// Fees and gas limit recorded in signed EIP-2718 bytes. Bytes that do not decode as a
    /// transaction (synthetic or legacy rows) record zero everywhere, like the `0004`
    /// backfill.
    pub fn from_raw(raw: &[u8]) -> Self {
        let mut buffer = raw;
        TxEnvelope::decode_2718(&mut buffer).map_or_else(
            |_| Self::default(),
            |envelope| Self {
                max_fee_per_gas: envelope.max_fee_per_gas(),
                max_priority_fee_per_gas: envelope.max_priority_fee_per_gas().unwrap_or_default(),
                gas_limit: envelope.gas_limit(),
            },
        )
    }

    /// Per-field maximum of two envelopes' parameters.
    pub fn max(self, other: Self) -> Self {
        Self {
            max_fee_per_gas: self.max_fee_per_gas.max(other.max_fee_per_gas),
            max_priority_fee_per_gas: self
                .max_priority_fee_per_gas
                .max(other.max_priority_fee_per_gas),
            gas_limit: self.gas_limit.max(other.gas_limit),
        }
    }
}

/// One signed envelope of a settlement. Attempt zero is the bytes committed at admission;
/// each fee bump adds the next attempt with the same calldata and nonce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    /// Zero for the committed bytes, then one per replacement.
    pub attempt: u32,
    /// Hash of the exact signed bytes.
    pub transaction_hash: B256,
    /// Exact signed bytes.
    pub raw_transaction: Bytes,
    /// Fee parameters signed into the envelope.
    pub fees: SettlementFees,
    /// Operator clock when the envelope was signed (unix seconds).
    pub created_at: u64,
    /// Send attempts recorded by [`OrderBookStorage::note_broadcast`].
    pub broadcast_attempts: u32,
    /// Operator clock of the latest recorded send attempt (unix seconds).
    pub last_broadcast_at: Option<u64>,
}

/// A fee-bumped replacement envelope, persisted by [`OrderBookStorage::replace_envelope`]
/// before it is broadcast.
#[derive(Clone, Debug)]
pub struct NewEnvelope {
    /// Hash of the exact signed bytes.
    pub transaction_hash: B256,
    /// Exact signed bytes; the same calldata and nonce as the settlement's other envelopes.
    pub raw_transaction: Bytes,
    /// Fee parameters signed into the envelope.
    pub fees: SettlementFees,
    /// Operator clock when the envelope was signed (unix seconds).
    pub created_at: u64,
}

/// The finalized receipt evidence supplied by the chain reconciliation worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlementReceipt {
    /// Whether the Exchange transaction succeeded.
    pub success: bool,
    /// Finalized inclusion block number.
    pub block_number: u64,
    /// Finalized inclusion block hash.
    pub block_hash: B256,
}

/// An unfinalized receipt observed at `latest`. It may change or vanish on a reorg.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinedReceipt {
    /// Whether execution succeeded in the observed block.
    pub success: bool,
    /// Observed inclusion height.
    pub block_number: u64,
    /// Observed inclusion block hash.
    pub block_hash: B256,
}

/// Public settlement state plus private recovery bytes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettlementRecord {
    /// Position in the shared event sequence; the `Trade.sequence` reported to clients.
    #[serde(skip)]
    pub sequence: i64,
    /// Hash of the current envelope: the committed bytes, the latest fee-bumped replacement
    /// while unmined, or the envelope whose receipt was recorded. Any envelope hash of the
    /// settlement resolves to this record in lookups.
    pub transaction_hash: B256,
    /// Operator that signed the transaction.
    pub operator: Address,
    /// Transaction nonce owned by this durable intent; shared by every envelope.
    pub nonce: u64,
    /// Attempt number of the current envelope: zero for the committed bytes, then one per
    /// fee bump.
    #[serde(default)]
    pub attempt: u32,
    /// Fee parameters of the current envelope. Zero for rows committed before envelopes were
    /// recorded.
    #[serde(default)]
    pub fees: SettlementFees,
    /// Exact matching plan submitted to Exchange.
    pub plan: Plan,
    /// Durable lifecycle state. The `settlements.status` column is authoritative; this copy
    /// is kept in the JSON record for older readers and overwritten on decode.
    pub status: SettlementStatus,
    /// Operator clock when the settlement was committed (unix seconds).
    #[serde(default)]
    pub committed_at: u64,
    /// Latest unfinalized receipt; set while [`SettlementStatus::Mined`], cleared otherwise.
    #[serde(default)]
    pub mined: Option<MinedReceipt>,
    /// Consecutive receipt lookups that found nothing while this settlement was `mined`.
    /// Incremented by [`OrderBookStorage::note_receipt_miss`] and reset to zero whenever a
    /// receipt is observed again ([`OrderBookStorage::mark_mined`]) or the settlement leaves
    /// the mined state. The recovery worker uses it as hysteresis before
    /// [`OrderBookStorage::mark_unmined`], so one missed RPC read does not trigger a rebroadcast.
    #[serde(default)]
    pub receipt_misses: u32,
    /// Present after finalized success or revert; absent for an abandoned settlement whose
    /// nonce was consumed by another transaction.
    pub receipt: Option<SettlementReceipt>,
    /// Operator clock when the finalized receipt was applied (unix seconds).
    #[serde(default)]
    pub confirmed_at: Option<u64>,
    /// Exact signed bytes of the current envelope for rebroadcast; never serialized.
    #[serde(skip)]
    pub raw_transaction: Bytes,
}

impl SettlementRecord {
    /// Condition traded, derived from the taker's position identifier.
    pub fn condition(&self) -> ConditionId {
        ConditionId::from_position(self.plan.taker.order.token_id)
    }

    /// Sequence as the unsigned value reported to clients. Sequences come from a `BIGSERIAL`
    /// or `events_seq`, both of which start at 1, so a negative value cannot be stored.
    pub fn sequence_u64(&self) -> u64 {
        u64::try_from(self.sequence).unwrap_or_default()
    }

    /// The trade's public id: `keccak256(abi.encode(takerHash, makerHashes,
    /// makerFillAmounts, sequence))`, as the TS operator derives its proposal id.
    pub fn trade_id(&self) -> B256 {
        let makers = self.plan.makers.iter();
        keccak256(
            (
                self.plan.taker.order.id,
                makers.clone().map(|fill| fill.order_id).collect::<Vec<_>>(),
                makers.map(|fill| fill.maker_fill_amount).collect::<Vec<_>>(),
                U256::from(self.sequence_u64()),
            )
                .abi_encode_params(),
        )
    }
}

/// Maker-asset quantity reserved for one signed order.
#[derive(Clone, Debug)]
pub struct OrderReservation {
    /// Signed order hash.
    pub order_id: B256,
    /// Proposed spend in base units.
    pub amount: U256,
    /// Maker asset the order gives up with this settlement beyond `amount`, in base units:
    /// a taker buy filled below its limit no longer needs it for the shares it is for, but
    /// the chain still counts it. Zero for makers and sells. It is held like `amount`
    /// (released if the settlement fails, kept if it confirms) and never spent.
    pub slack: U256,
    /// Remaining amount verified against the chain while the settlement lock is held.
    pub available: U256,
}

/// Asset spend reserved against an owner's independently verified balance.
#[derive(Clone, Debug)]
pub struct AssetReservation {
    /// Account supplying the asset.
    pub owner: Address,
    /// ERC-20 collateral or position contract.
    pub token: Address,
    /// Position identifier; absent for ERC-20 collateral.
    pub token_id: Option<U256>,
    /// Proposed spend in base units.
    pub amount: U256,
    /// Balance verified against the chain while the settlement lock is held.
    pub available: U256,
}

/// A prepared and signed transaction, committed atomically with its reservations.
#[derive(Clone, Debug)]
pub struct NewSettlement {
    /// Exact Exchange matching plan.
    pub plan: Plan,
    /// Hash of the signed envelope.
    pub transaction_hash: B256,
    /// Signed envelope, ready for broadcast only after commit succeeds.
    pub raw_transaction: Bytes,
    /// Operator transaction nonce.
    pub nonce: u64,
    /// Operator clock at commitment (unix seconds).
    pub committed_at: u64,
    /// Per-order reservations, including the taker.
    pub orders: Vec<OrderReservation>,
    /// All asset spends, aggregated and checked again at commit.
    pub assets: Vec<AssetReservation>,
}

/// Owns the preparation/finalization lock for the chain.
/// The chain lock serializes preparation, not the lifetime of pending transactions.
/// Dropping this guard rolls back; only [`SettlementGuard::commit`] persists its writes.
#[derive(Debug)]
pub struct SettlementGuard {
    tx: Transaction<'static, Postgres>,
    chain_id: String,
    exchange: Address,
    operator: Address,
    max_unmined: u32,
}

impl OrderBookStorage {
    /// Serialize preparation and finalization across all Exchanges on the chain.
    /// Chain reads must occur after acquiring this guard so a competing finalization cannot
    /// release reservations between balance observation and persistence.
    pub async fn begin(&self, operator: Address) -> Result<SettlementGuard, StorageError> {
        let mut tx = self.pool.begin().await?;
        lock(&mut tx, &self.chain_id).await?;
        Ok(SettlementGuard {
            tx,
            chain_id: self.chain_id.clone(),
            exchange: self.exchange,
            operator,
            max_unmined: self.max_unmined,
        })
    }

    /// Unmined and mined settlements for this Exchange in nonce order (then sequence), the
    /// order in which they must be rebroadcast.
    pub async fn unresolved_settlements(&self) -> Result<Vec<SettlementRecord>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT {SETTLEMENT_COLUMNS} FROM settlements s WHERE s.chain_id=$1 AND s.exchange=$2 \
             AND s.status IN ({UNRESOLVED}) ORDER BY s.nonce, s.sequence"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(decode).collect()
    }

    /// Counts of `pending`, `retrying`, and `mined` settlements for this Exchange, with the
    /// commitment time of the oldest unmined one, for `orderbook_health` reporting.
    pub async fn unresolved_summary(&self) -> Result<UnresolvedSummary, StorageError> {
        let row = sqlx::query(&format!(
            "SELECT count(*) FILTER (WHERE status='pending') AS pending, \
             count(*) FILTER (WHERE status='retrying') AS retrying, \
             count(*) FILTER (WHERE status='mined') AS mined, \
             MIN(COALESCE((record->>'committed_at')::bigint, 0)) FILTER (WHERE status IN ({UNMINED})) AS oldest \
             FROM settlements WHERE chain_id=$1 AND exchange=$2 AND status IN ({UNRESOLVED})"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .fetch_one(&self.pool)
        .await?;
        Ok(UnresolvedSummary {
            pending: unsigned(row.try_get("pending")?, "pending settlement count is negative")?,
            retrying: unsigned(row.try_get("retrying")?, "retrying settlement count is negative")?,
            mined: unsigned(row.try_get("mined")?, "mined settlement count is negative")?,
            oldest_pending_committed_at: row
                .try_get::<Option<i64>, _>("oldest")?
                .map(|oldest| unsigned(oldest, "stored committed_at is negative"))
                .transpose()?,
        })
    }

    /// Asset quantity of `owner` reserved by unresolved settlements anywhere on this chain,
    /// read from the pool without the chain lock. The answer may be stale by the time it is
    /// used; admission must re-check through [`SettlementGuard::reserved_asset`].
    pub async fn reserved_asset(
        &self,
        owner: Address,
        token: Address,
        token_id: Option<U256>,
    ) -> Result<U256, StorageError> {
        reserved_asset(&self.pool, &self.chain_id, owner, token, token_id).await
    }

    /// Everything `owner` has promised in one asset, read from the pool without the chain
    /// lock. See [`SettlementGuard::committed_asset`] for the definition; admission must
    /// re-check through the guard because this answer may be stale by the time it is used.
    pub async fn committed_asset(
        &self,
        owner: Address,
        token: Address,
        token_id: Option<U256>,
        now: u64,
        strict: bool,
    ) -> Result<U256, StorageError> {
        committed_asset(
            &self.pool,
            &self.chain_id,
            self.exchange,
            owner,
            token,
            token_id,
            now,
            strict,
        )
        .await
    }

    /// Read a settlement by any of its envelope hashes, without exposing its signed bytes
    /// through serialization.
    pub async fn settlement(&self, hash: B256) -> Result<Option<SettlementRecord>, StorageError> {
        let row = sqlx::query(&format!(
            "SELECT {SETTLEMENT_COLUMNS} FROM settlements s WHERE s.chain_id=$1 AND s.exchange=$2 AND {BY_ENVELOPE_HASH}"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(hash.as_slice())
        .fetch_optional(&self.pool)
        .await?;
        row.map(decode).transpose()
    }

    /// Every envelope of the settlement identified by any of its hashes, oldest attempt
    /// first. Empty when no settlement has the hash.
    pub async fn envelopes(&self, hash: B256) -> Result<Vec<Envelope>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT env.attempt, env.transaction_hash, env.raw_transaction, \
             env.max_fee_per_gas::text AS max_fee_per_gas, \
             env.max_priority_fee_per_gas::text AS max_priority_fee_per_gas, env.gas_limit, \
             env.created_at, env.broadcast_attempts, env.last_broadcast_at \
             FROM settlement_envelopes env JOIN settlements s ON s.sequence = env.settlement_id \
             WHERE s.chain_id=$1 AND s.exchange=$2 AND {BY_ENVELOPE_HASH} ORDER BY env.attempt"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(hash.as_slice())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(decode_envelope).collect()
    }

    /// Record a send attempt of the envelope with `hash`, whatever its outcome. Best effort
    /// bookkeeping for operators; an unknown hash is not an error.
    pub async fn note_broadcast(&self, hash: B256, now: u64) -> Result<(), StorageError> {
        sqlx::query(
            "UPDATE settlement_envelopes SET broadcast_attempts = broadcast_attempts + 1, last_broadcast_at = $2 \
             WHERE transaction_hash = $1",
        )
        .bind(hash.as_slice())
        .bind(clock(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Persist a fee-bumped replacement for the unmined settlement whose *current* envelope
    /// is `hash`: the next attempt is inserted, the settlement becomes `retrying`, and its
    /// current hash and bytes follow the replacement. Commit this before broadcasting the
    /// new bytes. A settlement that is mined or terminal cannot be replaced, and a `hash`
    /// that is no longer current fails with [`SettlementConflict::Superseded`] so two
    /// recovery workers cannot both bump the same observation.
    pub async fn replace_envelope(
        &self,
        hash: B256,
        envelope: NewEnvelope,
    ) -> Result<SettlementRecord, StorageError> {
        if envelope.raw_transaction.is_empty()
            || keccak256(&envelope.raw_transaction) != envelope.transaction_hash
        {
            return Err(SettlementConflict::Internal(
                "replacement envelope does not match its hash",
            )
            .into());
        }
        let mut tx = self.pool.begin().await?;
        let mut record = self.lock_current(&mut tx, hash).await?;
        if !record.status.is_unmined() {
            return Err(SettlementConflict::Internal(
                "only an unmined settlement can take a replacement envelope",
            )
            .into());
        }
        let latest: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(attempt), 0) FROM settlement_envelopes WHERE settlement_id=$1",
        )
        .bind(record.sequence)
        .fetch_one(&mut *tx)
        .await?;
        let attempt = u32::try_from(latest)
            .map_err(|_| decode_error("stored envelope attempt is negative"))?
            .checked_add(1)
            .ok_or(SettlementConflict::Internal("envelope attempts exhausted"))?;
        insert_envelope(
            &mut tx,
            record.sequence,
            attempt,
            envelope.transaction_hash,
            &envelope.raw_transaction,
            envelope.fees,
            envelope.created_at,
        )
        .await?;
        record.status = SettlementStatus::Retrying;
        record.transaction_hash = envelope.transaction_hash;
        record.raw_transaction = envelope.raw_transaction;
        record.attempt = attempt;
        record.fees = envelope.fees;
        record.mined = None;
        record.receipt_misses = 0;
        update_settlement(&mut tx, &record).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Page through settlements, optionally restricted to a party, a condition, or an order.
    pub async fn list_settlements(
        &self,
        filter: &TradeFilter,
        page: &Page,
    ) -> Result<Vec<SettlementRecord>, StorageError> {
        let mut query = self.settlements_where(filter);
        pg::paginate(&mut query, "s.sequence", page);
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.into_iter().map(decode).collect()
    }

    /// Fill `trade_id` on rows written before migration 0008, in sequence batches. Each
    /// row's id is a pure function of its stored plan and sequence, so concurrent
    /// instances backfilling the same rows write the same values.
    pub(super) async fn backfill_trade_ids(&self) -> Result<u64, StorageError> {
        const BATCH: i64 = 500;
        let mut filled = 0;
        loop {
            let rows = sqlx::query(&format!(
                "SELECT {SETTLEMENT_COLUMNS} FROM settlements s WHERE s.trade_id IS NULL \
                 ORDER BY s.sequence LIMIT $1"
            ))
            .bind(BATCH)
            .fetch_all(&self.pool)
            .await?;
            if rows.is_empty() {
                return Ok(filled);
            }
            let (sequences, ids): (Vec<i64>, Vec<Vec<u8>>) = rows
                .into_iter()
                .map(|row| decode(row).map(|record| (record.sequence, record.trade_id().to_vec())))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .unzip();
            filled += sqlx::query(
                "UPDATE settlements s SET trade_id = v.trade_id \
                 FROM UNNEST($1::BIGINT[], $2::BYTEA[]) AS v(sequence, trade_id) \
                 WHERE s.sequence = v.sequence AND s.trade_id IS NULL",
            )
            .bind(&sequences)
            .bind(&ids)
            .execute(&self.pool)
            .await?
            .rows_affected();
        }
    }

    /// Visit the confirmed settlements of `condition` that confirmed before `until` (Unix
    /// seconds, exclusive), most recent confirmation first and by descending sequence
    /// within a second, until `visit` returns `false`. Each comes with its confirmation
    /// time: `confirmed_at`, or `committed_at` for rows finalized before it was recorded.
    pub async fn scan_confirmed(
        &self,
        condition: ConditionId,
        until: Option<u64>,
        mut visit: impl FnMut(u64, SettlementRecord) -> bool + Send,
    ) -> Result<(), StorageError> {
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "SELECT * FROM (SELECT {SETTLEMENT_COLUMNS}, {CONFIRMED_AT} AS confirmed_at \
             FROM settlements s WHERE s.chain_id = "
        ));
        query
            .push_bind(&self.chain_id)
            .push(" AND s.exchange = ")
            .push_bind(self.exchange.to_vec())
            .push(" AND s.condition_id = ")
            .push_bind(condition.0.to_vec())
            .push(" AND s.status = 'confirmed') c");
        if let Some(until) = until {
            query.push(" WHERE c.confirmed_at < ").push_bind(clock(until));
        }
        query.push(" ORDER BY c.confirmed_at DESC, c.sequence DESC");
        let mut rows = query.build().fetch(&self.pool);
        while let Some(row) = rows.try_next().await? {
            let at = unsigned(row.try_get("confirmed_at")?, "stored confirmed_at is negative")?;
            if !visit(at, decode(row)?) {
                break;
            }
        }
        Ok(())
    }

    /// Conditions a summary covers when none are named: those with a live order not expired
    /// at `now` or a settlement confirmed after `cutoff` (Unix seconds, exclusive), ordered
    /// by condition id.
    pub async fn active_conditions(
        &self,
        now: u64,
        cutoff: u64,
    ) -> Result<Vec<ConditionId>, StorageError> {
        let rows: Vec<Vec<u8>> = sqlx::query_scalar(&format!(
            "SELECT condition_id FROM (\
                 SELECT o.condition_id FROM orders o \
                 WHERE o.chain_id=$1 AND o.exchange=$2 AND o.status='live' \
                   AND (o.expiration IS NULL OR o.expiration > $3) \
                 UNION \
                 SELECT s.condition_id FROM settlements s \
                 WHERE s.chain_id=$1 AND s.exchange=$2 AND s.status='confirmed' \
                   AND {CONFIRMED_AT} > $4\
             ) c ORDER BY condition_id"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.to_vec())
        .bind(clock(now))
        .bind(clock(cutoff))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|bytes| {
                (bytes.len() == 31)
                    .then(|| ConditionId(FixedBytes::from_slice(&bytes)))
                    .ok_or_else(|| decode_error("stored condition_id is not 31 bytes"))
            })
            .collect()
    }

    /// `SELECT` of this chain and Exchange's settlements (aliased `s`) narrowed by `filter`;
    /// ordering and limits are left to the caller.
    fn settlements_where(&self, filter: &TradeFilter) -> QueryBuilder<'static, Postgres> {
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "SELECT {SETTLEMENT_COLUMNS} FROM settlements s WHERE s.chain_id = "
        ));
        query
            .push_bind(self.chain_id.clone())
            .push(" AND s.exchange = ")
            .push_bind(self.exchange.to_vec());
        if let Some(condition) = filter.condition {
            query.push(" AND s.condition_id = ").push_bind(condition.0.to_vec());
        }
        if let Some(account) = filter.account {
            query
                .push(" AND EXISTS (SELECT 1 FROM settlement_parties p WHERE p.settlement_id = s.sequence AND p.account = ")
                .push_bind(account.to_vec())
                .push(")");
        }
        if let Some(hash) = filter.hash {
            query
                .push(" AND EXISTS (SELECT 1 FROM settlement_parties p WHERE p.settlement_id = s.sequence AND p.order_hash = ")
                .push_bind(hash.to_vec())
                .push(")");
        }
        if let Some(id) = filter.id {
            query.push(" AND s.trade_id = ").push_bind(id.to_vec());
        }
        if let Some(statuses) = filter.statuses {
            query
                .push(" AND s.status = ANY(")
                .push_bind(statuses.iter().map(|status| status.as_str()).collect::<Vec<_>>())
                .push(")");
        }
        query
    }

    /// Record an unfinalized receipt for the envelope with `transaction_hash`: an unmined or
    /// mined settlement becomes mined with the latest observation, and that envelope becomes
    /// the current one (a bump can race inclusion of older bytes). Finalized settlements are
    /// returned unchanged.
    pub async fn mark_mined(
        &self,
        transaction_hash: B256,
        receipt: MinedReceipt,
    ) -> Result<SettlementRecord, StorageError> {
        let mut tx = self.pool.begin().await?;
        let mut record = self.lock_settlement(&mut tx, transaction_hash).await?;
        if record.status.is_terminal() {
            tx.commit().await?;
            return Ok(record);
        }
        select_envelope(&mut tx, &mut record, transaction_hash).await?;
        record.status = SettlementStatus::Mined;
        record.mined = Some(receipt);
        record.receipt_misses = 0;
        update_settlement(&mut tx, &record).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// A receipt lookup for a `mined` settlement found nothing: count the miss so the
    /// recovery worker can require several in a row before [`Self::mark_unmined`]. Any other
    /// state is returned unchanged. `transaction_hash` must be the current envelope; a
    /// superseded hash fails with [`SettlementConflict::Superseded`].
    pub async fn note_receipt_miss(
        &self,
        transaction_hash: B256,
    ) -> Result<SettlementRecord, StorageError> {
        let mut tx = self.pool.begin().await?;
        let mut record = self.lock_current(&mut tx, transaction_hash).await?;
        if record.status != SettlementStatus::Mined {
            tx.commit().await?;
            return Ok(record);
        }
        record.receipt_misses = record.receipt_misses.saturating_add(1);
        update_settlement(&mut tx, &record).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// The observed receipt vanished: mined becomes unmined again (`pending` for the
    /// committed bytes, `retrying` for a replacement) so the current bytes are rebroadcast.
    /// Later settlements may already be unmined; after a reorg all legitimately wait for the
    /// chain, and the pipeline bound counts them. `transaction_hash` must be the current
    /// envelope; a superseded hash fails with [`SettlementConflict::Superseded`].
    pub async fn mark_unmined(
        &self,
        transaction_hash: B256,
    ) -> Result<SettlementRecord, StorageError> {
        let mut guard = self.begin(Address::ZERO).await?;
        let mut record = self.lock_current(&mut guard.tx, transaction_hash).await?;
        if record.status != SettlementStatus::Mined {
            guard.tx.commit().await?;
            return Ok(record);
        }
        record.status = SettlementStatus::unmined_for(record.attempt);
        record.mined = None;
        record.receipt_misses = 0;
        update_settlement(&mut guard.tx, &record).await?;
        guard.tx.commit().await?;
        Ok(record)
    }

    /// Commit a verified finalized receipt for the envelope with `transaction_hash`, updating
    /// fills exactly once and releasing reservations. That envelope becomes the settlement's
    /// current hash, even if a later bump had replaced it. Success marks fully settled orders
    /// `matched` (a `live` one, or one that expired while the settlement was in flight); a
    /// revert returns orders that were only matched through this settlement to
    /// `live`, except immediate (`fok`, `fak`) orders, which never rest and become
    /// `cancelled`. The caller must establish finality; an absent receipt or timeout must
    /// never call this method.
    pub async fn finalize(
        &self,
        transaction_hash: B256,
        success: bool,
        block_number: u64,
        block_hash: B256,
        now: u64,
    ) -> Result<SettlementRecord, StorageError> {
        let receipt = SettlementReceipt { success, block_number, block_hash };
        self.resolve(transaction_hash, Some(receipt), now).await
    }

    /// Resolve a settlement whose transaction can never be included: its nonce was consumed
    /// by a different transaction in a finalized block. Reservations are released and orders
    /// reopened exactly as for a revert, and the record becomes `reverted` with no receipt.
    /// The caller must establish that the consuming transaction is finalized.
    pub async fn abandon(
        &self,
        transaction_hash: B256,
        now: u64,
    ) -> Result<SettlementRecord, StorageError> {
        self.resolve(transaction_hash, None, now).await
    }

    async fn resolve(
        &self,
        transaction_hash: B256,
        receipt: Option<SettlementReceipt>,
        now: u64,
    ) -> Result<SettlementRecord, StorageError> {
        let success = receipt.as_ref().is_some_and(|receipt| receipt.success);
        let mut guard = self.begin(Address::ZERO).await?;
        let mut record = self.lock_settlement(&mut guard.tx, transaction_hash).await?;
        let id = record.sequence;
        if record.status.is_terminal() {
            if record.receipt != receipt {
                return Err(SettlementConflict::Internal(
                    "finalized receipt differs from the committed outcome",
                )
                .into());
            }
            guard.tx.commit().await?;
            return Ok(record);
        }
        if receipt.is_some() {
            select_envelope(&mut guard.tx, &mut record, transaction_hash).await?;
        }
        // Hash order: the per-order updates below lock rows in the same order every other
        // multi-row order write uses.
        let reservations = sqlx::query(
            "SELECT order_hash, amount::text AS amount, slack::text AS slack \
             FROM settlement_order_reservations WHERE settlement_id=$1 ORDER BY order_hash",
        )
        .bind(id)
        .fetch_all(&mut *guard.tx)
        .await?;
        let mut reserved = Vec::with_capacity(reservations.len());
        for reservation in reservations {
            let hash = B256::from_slice(&reservation.try_get::<Vec<u8>, _>("order_hash")?);
            let amount: String = reservation.try_get("amount")?;
            let slack: String = reservation.try_get("slack")?;
            reserved.push((hash, amount, slack));
        }
        if success {
            // The fill is settled and the slack given up for good; a failure releases both
            // with the reservation rows below.
            for (hash, amount, slack) in &reserved {
                let updated = sqlx::query(
                    "UPDATE orders SET settled_amount=settled_amount+$4::text::numeric, \
                     slack_amount=slack_amount+$5::text::numeric \
                     WHERE chain_id=$1 AND exchange=$2 AND order_hash=$3",
                )
                .bind(&self.chain_id)
                .bind(self.exchange.as_slice())
                .bind(hash.as_slice())
                .bind(amount)
                .bind(slack)
                .execute(&mut *guard.tx)
                .await?;
                if updated.rows_affected() != 1 {
                    return Err(RESERVED_ORDER_MISSING.into());
                }
            }
        }
        sqlx::query("DELETE FROM settlement_order_reservations WHERE settlement_id=$1")
            .bind(id)
            .execute(&mut *guard.tx)
            .await?;
        sqlx::query("DELETE FROM settlement_asset_reservations WHERE settlement_id=$1")
            .bind(id)
            .execute(&mut *guard.tx)
            .await?;
        // Reservations are gone, so pending amounts and pending slack now exclude this
        // settlement.
        for (hash, _, _) in &reserved {
            let Some(order) = guard.get_order(*hash).await? else {
                return Err(RESERVED_ORDER_MISSING.into());
            };
            let maker_amount = order.record.order.maker_amount;
            let settled = order.settled_amount.saturating_add(order.slack_amount);
            let committed = settled.saturating_add(order.pending_total());
            // An order that expired between reservation and mining (the sweep runs outside
            // the chain lock) is as settled as a live one once the chain filled it. Slack
            // counts like a fill: the order is whole once it has every share it is for.
            if success
                && matches!(order.status, OrderStatus::Live | OrderStatus::Expired)
                && settled == maker_amount
            {
                guard.set_status(*hash, order.status, OrderStatus::Matched).await?;
            } else if !success && order.status == OrderStatus::Matched && committed < maker_amount {
                let reopened = match order.record.order_type {
                    OrderType::Gtc | OrderType::Gtd => OrderStatus::Live,
                    OrderType::Fok | OrderType::Fak => OrderStatus::Cancelled,
                };
                guard.set_status(*hash, OrderStatus::Matched, reopened).await?;
            }
        }
        record.status =
            if success { SettlementStatus::Confirmed } else { SettlementStatus::Reverted };
        record.mined = None;
        record.receipt = receipt;
        record.confirmed_at = Some(now);
        update_settlement(&mut guard.tx, &record).await?;
        guard.tx.commit().await?;
        Ok(record)
    }

    /// Lock the settlement whose current envelope is `transaction_hash`. The worker decides
    /// from a snapshot of the record; this is the compare half of its compare-and-set, so a
    /// decision made against bytes another writer has since replaced cannot be applied.
    async fn lock_current(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        transaction_hash: B256,
    ) -> Result<SettlementRecord, StorageError> {
        let record = self.lock_settlement(tx, transaction_hash).await?;
        if record.transaction_hash != transaction_hash {
            return Err(SettlementConflict::Superseded(
                "settlement envelope is no longer the current one",
            )
            .into());
        }
        Ok(record)
    }

    /// Lock the settlement row owning any envelope with `transaction_hash`.
    async fn lock_settlement(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        transaction_hash: B256,
    ) -> Result<SettlementRecord, StorageError> {
        let row = sqlx::query(&format!(
            "SELECT {SETTLEMENT_COLUMNS} FROM settlements s WHERE s.chain_id=$1 AND s.exchange=$2 AND {BY_ENVELOPE_HASH} FOR UPDATE"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(transaction_hash.as_slice())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(StorageError::SettlementNotFound)?;
        decode(row)
    }
}

impl SettlementGuard {
    /// Read an accepted order using the connection already held by this guard.
    pub async fn get_order(&mut self, id: B256) -> Result<Option<StoredOrder>, StorageError> {
        let row = sqlx::query(&format!(
            "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id=$1 AND o.exchange=$2 AND o.order_hash=$3"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(id.as_slice())
        .fetch_optional(&mut *self.tx)
        .await?;
        row.map(pg::decode).transpose()
    }

    /// Live, unexpired makers accepted before `before` in arrival order, without acquiring a
    /// second pool connection while locks are held.
    pub async fn makers(
        &mut self,
        condition: ConditionId,
        before: i64,
        limit: usize,
        now: u64,
    ) -> Result<Vec<StoredOrder>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id=$1 AND o.exchange=$2 AND o.condition_id=$3 \
             AND o.status='live' AND (o.expiration IS NULL OR o.expiration > $4) AND o.sequence<$5 \
             ORDER BY o.sequence LIMIT $6"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(condition.0.as_slice())
        .bind(clock(now))
        .bind(before)
        .bind(bound(limit.saturating_add(1))?)
        .fetch_all(&mut *self.tx)
        .await?;
        // A lower limit after restart must not silently omit better-priced makers.
        if rows.len() > limit {
            return Err(StorageError::BookFull);
        }
        rows.into_iter().map(pg::decode).collect()
    }

    /// The operator's most recently committed unmined settlement on this chain, if any. One
    /// unmined elsewhere on the chain for another Exchange is a conflict: the exact bytes
    /// model needs one nonce owner.
    pub async fn pending_unmined(&mut self) -> Result<Option<SettlementRecord>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT s.exchange, {SETTLEMENT_COLUMNS} FROM settlements s WHERE s.chain_id=$1 \
             AND s.status IN ({UNMINED}) AND s.operator=$2 ORDER BY s.sequence"
        ))
        .bind(&self.chain_id)
        .bind(self.operator.as_slice())
        .fetch_all(&mut *self.tx)
        .await?;
        let mut pending = None;
        for row in rows {
            let exchange: Vec<u8> = row.try_get("exchange")?;
            if exchange != self.exchange.as_slice() {
                return Err(OTHER_EXCHANGE_BUSY.into());
            }
            pending = Some(decode(row)?);
        }
        Ok(pending)
    }

    /// Number of the operator's unmined (`pending` or `retrying`) settlements on this chain:
    /// the occupied slots of the admission pipeline. One unmined for another Exchange is a
    /// conflict, as for [`Self::pending_unmined`].
    pub async fn unmined_count(&mut self) -> Result<u64, StorageError> {
        let row = sqlx::query(&format!(
            "SELECT count(*) FILTER (WHERE exchange=$3) AS ours, count(*) FILTER (WHERE exchange<>$3) AS others \
             FROM settlements WHERE chain_id=$1 AND operator=$2 AND status IN ({UNMINED})"
        ))
        .bind(&self.chain_id)
        .bind(self.operator.as_slice())
        .bind(self.exchange.as_slice())
        .fetch_one(&mut *self.tx)
        .await?;
        if row.try_get::<i64, _>("others")? != 0 {
            return Err(OTHER_EXCHANGE_BUSY.into());
        }
        unsigned(row.try_get("ours")?, "unmined settlement count is negative")
    }

    /// Asset quantity of `owner` reserved by unresolved settlements anywhere on this chain.
    /// Admission subtracts this from the observed balance so a maker's other commitments
    /// (including other conditions sharing the same collateral) are not matched twice.
    pub async fn reserved_asset(
        &mut self,
        owner: Address,
        token: Address,
        token_id: Option<U256>,
    ) -> Result<U256, StorageError> {
        reserved_asset(&mut *self.tx, &self.chain_id, owner, token, token_id).await
    }

    /// Everything `owner` has promised in the asset `(token, token_id)`: with `strict`,
    /// the live, unexpired `remaining` of the owner's orders on this Exchange that give the
    /// asset (a buy gives collateral, a sell gives its position) plus the asset reserved
    /// by unresolved settlements anywhere on the chain; without `strict`, only the latter,
    /// exactly [`Self::reserved_asset`]. Per order, `remaining` is
    /// `remaining_at_validation − settled_amount − slack_amount − pending reservations −
    /// pending slack` floored at zero, the [`StoredOrder::remaining`] definition, so the identity
    /// `committed = Σ live remaining() + reserved_asset` holds. A position key counts only
    /// sells of that `token_id`; a collateral key counts every buy. Orders of another
    /// Exchange are not this book's promises and are not counted; reservations are
    /// chain-wide, like `reserved_asset`.
    ///
    /// Admission compares `available − committed` against what the taker offers. The
    /// taker's own hash is never live when this is called (a live row is already rejected
    /// as a duplicate), and its own pending reservations are part of the reserved half
    /// while the offered amount already excludes them, so no self-exclusion is needed.
    pub async fn committed_asset(
        &mut self,
        owner: Address,
        token: Address,
        token_id: Option<U256>,
        now: u64,
        strict: bool,
    ) -> Result<U256, StorageError> {
        committed_asset(
            &mut *self.tx,
            &self.chain_id,
            self.exchange,
            owner,
            token,
            token_id,
            now,
            strict,
        )
        .await
    }

    /// Whether `maker` signed a cancel naming `hash` before this book ever accepted it, read
    /// under the chain lock so a cancel landing between the pool read and the lock is seen.
    pub async fn tombstoned(&mut self, hash: B256, maker: Address) -> Result<bool, StorageError> {
        pg::tombstoned(&mut *self.tx, &self.chain_id, self.exchange, hash, maker).await
    }

    /// Highest nonce of the operator's settlements on this chain in any status. Every
    /// stored nonce is consumed or will be (an unmined settlement is rebroadcast until it
    /// is), so the next settlement must take at least one more, even when the provider's
    /// pending count lags a finalized settlement.
    pub async fn max_nonce(&mut self) -> Result<Option<u64>, StorageError> {
        let nonce: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(nonce) FROM settlements WHERE chain_id=$1 AND operator=$2",
        )
        .bind(&self.chain_id)
        .bind(self.operator.as_slice())
        .fetch_one(&mut *self.tx)
        .await?;
        nonce.map(|nonce| unsigned(nonce, "stored nonce is negative")).transpose()
    }

    /// Highest nonce of the operator's unmined or mined settlements on this chain.
    /// Superseded by [`Self::max_nonce`] for nonce assignment: a finalized settlement's
    /// nonce is just as consumed as an unresolved one's, and a lagging provider can report
    /// a pending count below it.
    pub async fn max_unresolved_nonce(&mut self) -> Result<Option<u64>, StorageError> {
        let nonce: Option<i64> = sqlx::query_scalar(&format!(
            "SELECT MAX(nonce) FROM settlements WHERE chain_id=$1 AND operator=$2 AND status IN ({UNRESOLVED})"
        ))
        .bind(&self.chain_id)
        .bind(self.operator.as_slice())
        .fetch_one(&mut *self.tx)
        .await?;
        nonce.map(|nonce| unsigned(nonce, "stored nonce is negative")).transpose()
    }

    /// Insert an accepted order with `status`, or reopen an expired or invalid row with the
    /// same hash (new sequence and record; `settled_amount` resets because the fresh
    /// `remaining_at_validation` already reflects every on-chain fill, and `slack_amount`
    /// with it: the resubmission is again for every share its chain remaining buys at its
    /// limit). The per-condition cap
    /// counts live orders and applies when the new status is live. A live, matched, or
    /// cancelled row with this hash is the caller's duplicate check failing: a conflict.
    pub async fn insert_order(
        &mut self,
        record: OrderRecord,
        status: OrderStatus,
        limit: usize,
    ) -> Result<StoredOrder, StorageError> {
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT status FROM orders WHERE chain_id=$1 AND exchange=$2 AND order_hash=$3 FOR UPDATE",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(record.id.as_slice())
        .fetch_optional(&mut *self.tx)
        .await?;
        let existing = existing.as_deref().map(pg::parse_status).transpose()?;
        match existing {
            None | Some(OrderStatus::Expired | OrderStatus::Invalid) => {}
            Some(_) => {
                return Err(SettlementConflict::Internal("order hash is already accepted").into());
            }
        }
        if status == OrderStatus::Live {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM orders WHERE chain_id=$1 AND exchange=$2 AND condition_id=$3 AND status='live'",
            )
            .bind(&self.chain_id)
            .bind(self.exchange.as_slice())
            .bind(record.condition.0.as_slice())
            .fetch_one(&mut *self.tx)
            .await?;
            if count >= bound(limit)? {
                return Err(StorageError::BookFull);
            }
        }
        let sql = if existing.is_some() {
            format!(
                "WITH o AS (UPDATE orders SET status=$4, record=$5, settled_amount=0, slack_amount=0, \
                 sequence=nextval('events_seq') \
                 WHERE chain_id=$1 AND exchange=$2 AND order_hash=$3 AND condition_id=$6 RETURNING *) \
                 SELECT {ORDER_COLUMNS} FROM o"
            )
        } else {
            format!(
                "WITH o AS (INSERT INTO orders (chain_id, exchange, order_hash, condition_id, status, record) \
                 VALUES ($1, $2, $3, $6, $4, $5) RETURNING *) \
                 SELECT {ORDER_COLUMNS} FROM o"
            )
        };
        let row = sqlx::query(&sql)
            .bind(&self.chain_id)
            .bind(self.exchange.as_slice())
            .bind(record.id.as_slice())
            .bind(status.as_str())
            .bind(Json(&record))
            .bind(record.condition.0.as_slice())
            .fetch_one(&mut *self.tx)
            .await?;
        pg::decode(row)
    }

    /// Check all aggregate quantities and durably own the nonce before any network broadcast.
    /// The operator's unmined settlements must be below the storage's pipeline bound
    /// ([`OrderBookStorage::with_max_unmined`]). Nothing is visible until [`Self::commit`].
    pub async fn persist_settlement(
        &mut self,
        input: NewSettlement,
    ) -> Result<SettlementRecord, StorageError> {
        if self.unmined_count().await? >= u64::from(self.max_unmined) {
            return Err(
                SettlementConflict::OperatorBusy("operator's settlement pipeline is full").into()
            );
        }
        if input.raw_transaction.is_empty()
            || keccak256(&input.raw_transaction) != input.transaction_hash
        {
            return Err(
                SettlementConflict::Internal("signed transaction does not match its hash").into()
            );
        }
        let mut expected = BTreeMap::new();
        add_amount(&mut expected, input.plan.taker.order.id, input.plan.taker_fill_amount)?;
        for maker in &input.plan.makers {
            add_amount(&mut expected, maker.order_id, maker.maker_fill_amount)?;
        }
        if expected.values().any(|amount| amount.is_zero()) || input.plan.makers.is_empty() {
            return Err(SettlementConflict::PlanMismatch(
                "settlement plan must spend positive order quantities",
            )
            .into());
        }
        let mut orders = BTreeMap::<B256, (U256, U256)>::new();
        let mut slacks = BTreeMap::<B256, U256>::new();
        for reservation in input.orders {
            aggregate(
                &mut orders,
                reservation.order_id,
                reservation.amount,
                reservation.available,
                SettlementConflict::OrderUnavailable(
                    "aggregate order reservation exceeds the available amount",
                ),
            )?;
            let slack = slacks.entry(reservation.order_id).or_default();
            *slack = slack
                .checked_add(reservation.slack)
                .ok_or(SettlementConflict::PlanMismatch("reservation slack overflow"))?;
        }
        if orders.len() != expected.len()
            || orders.iter().any(|(id, (amount, _))| expected.get(id) != Some(amount))
        {
            return Err(SettlementConflict::PlanMismatch(
                "order reservations do not match the settlement plan",
            )
            .into());
        }
        // Lock every order row in one statement, in hash order (the order `cancel_orders`
        // uses), then evaluate each against committed and pending quantities.
        let hashes: Vec<Vec<u8>> = orders.keys().map(|id| id.to_vec()).collect();
        let locked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT order_hash FROM orders WHERE chain_id=$1 AND exchange=$2 \
             AND order_hash = ANY($3) ORDER BY order_hash FOR UPDATE) locked",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&hashes)
        .fetch_one(&mut *self.tx)
        .await?;
        if locked != bound(orders.len())? {
            return Err(UNACCEPTED_ORDER.into());
        }
        let mut fully_committed = Vec::new();
        for (id, (amount, available)) in &orders {
            let order = self.get_order(*id).await?.ok_or(UNACCEPTED_ORDER)?;
            reservable(order.status, order.record.expiration, input.committed_at)?;
            let maker_amount = order.record.order.maker_amount;
            let slack = slacks.get(id).copied().unwrap_or_default();
            // Slack counts like a fill towards the signed total and the chain's remaining:
            // the order no longer wants it, and the chain still holds it. An order whose
            // fills and slack reach its total is whole.
            let held = order
                .pending_amount
                .checked_add(order.pending_slack)
                .and_then(|sum| sum.checked_add(order.slack_amount))
                .and_then(|sum| sum.checked_add(*amount))
                .and_then(|sum| sum.checked_add(slack));
            let committed = held.and_then(|held| held.checked_add(order.settled_amount));
            if committed.is_none_or(|sum| sum > maker_amount) {
                return Err(SettlementConflict::OrderUnavailable(
                    "settlement exceeds the signed order's total maker amount",
                )
                .into());
            }
            if held.is_none_or(|sum| sum > *available) {
                return Err(SettlementConflict::OrderUnavailable(
                    "settlement exceeds the order's available amount",
                )
                .into());
            }
            if committed == Some(maker_amount) {
                fully_committed.push(*id);
            }
        }
        let mut assets = BTreeMap::<(Address, Address, Option<U256>), (U256, U256)>::new();
        for reservation in input.assets {
            aggregate(
                &mut assets,
                (reservation.owner, reservation.token, reservation.token_id),
                reservation.amount,
                reservation.available,
                SettlementConflict::AssetReserved(
                    "aggregate asset reservation exceeds the available balance",
                ),
            )?;
        }
        if assets.is_empty() {
            return Err(
                SettlementConflict::PlanMismatch("settlement requires asset reservations").into()
            );
        }
        // Owner balances can be shared across different Exchanges and operator accounts.
        // The chain lock protects this aggregate check until reservations are committed.
        // Mined but unfinalized reservations still count: the receipt may reorg away.
        for ((owner, token, token_id), (amount, available)) in &assets {
            let reserved = self.reserved_asset(*owner, *token, *token_id).await?;
            if reserved.checked_add(*amount).is_none_or(|total| total > *available) {
                return Err(SettlementConflict::AssetReserved(
                    "asset is reserved by another unresolved settlement",
                )
                .into());
            }
        }
        let mut record = SettlementRecord {
            sequence: 0,
            transaction_hash: input.transaction_hash,
            operator: self.operator,
            nonce: input.nonce,
            attempt: 0,
            fees: SettlementFees::from_raw(&input.raw_transaction),
            plan: input.plan,
            status: SettlementStatus::Pending,
            committed_at: input.committed_at,
            mined: None,
            receipt_misses: 0,
            receipt: None,
            confirmed_at: None,
            raw_transaction: input.raw_transaction,
        };
        let condition = record.condition();
        // The trade id commits to the sequence, so take it before the insert.
        let id: i64 =
            sqlx::query_scalar("SELECT nextval('events_seq')").fetch_one(&mut *self.tx).await?;
        record.sequence = id;
        sqlx::query(
            "INSERT INTO settlements (sequence, chain_id, exchange, operator, transaction_hash, \
             taker_order_hash, status, record, raw_transaction, nonce, condition_id, trade_id) \
             VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8, $9, $10, $11)",
        )
        .bind(id)
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(self.operator.as_slice())
        .bind(record.transaction_hash.as_slice())
        .bind(record.plan.taker.order.id.as_slice())
        .bind(Json(&record))
        .bind(record.raw_transaction.as_ref())
        .bind(
            i64::try_from(record.nonce)
                .map_err(|_| SettlementConflict::Internal("nonce exceeds bigint"))?,
        )
        .bind(condition.0.as_slice())
        .bind(record.trade_id().as_slice())
        .execute(&mut *self.tx)
        .await?;
        insert_envelope(
            &mut self.tx,
            id,
            0,
            record.transaction_hash,
            &record.raw_transaction,
            record.fees,
            record.committed_at,
        )
        .await?;
        for (order_id, (amount, _)) in orders {
            let slack = slacks.get(&order_id).copied().unwrap_or_default();
            sqlx::query("INSERT INTO settlement_order_reservations (settlement_id,order_hash,amount,slack) VALUES ($1,$2,$3::text::numeric,$4::text::numeric)")
                .bind(id).bind(order_id.as_slice()).bind(amount.to_string()).bind(slack.to_string()).execute(&mut *self.tx).await?;
        }
        for ((owner, token, token_id), (amount, _)) in assets {
            let token_id =
                token_id.map(|value| value.to_be_bytes::<32>().to_vec()).unwrap_or_default();
            sqlx::query("INSERT INTO settlement_asset_reservations (settlement_id,owner,token,token_id,amount) VALUES ($1,$2,$3,$4,$5::text::numeric)")
                .bind(id).bind(owner.as_slice()).bind(token.as_slice()).bind(token_id).bind(amount.to_string())
                .execute(&mut *self.tx).await?;
        }
        let taker = &record.plan.taker.order;
        let mut parties = vec![(taker.id, taker.maker)];
        parties.extend(record.plan.makers.iter().map(|fill| (fill.order_id, fill.maker)));
        for (order_hash, account) in parties {
            sqlx::query("INSERT INTO settlement_parties (settlement_id,order_hash,account) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING")
                .bind(id).bind(order_hash.as_slice()).bind(account.as_slice()).execute(&mut *self.tx).await?;
        }
        for order_id in fully_committed {
            self.set_status(order_id, OrderStatus::Live, OrderStatus::Matched).await?;
        }
        Ok(record)
    }

    /// Move live orders to a terminal or matched state. Rows not currently live are skipped.
    pub async fn close_orders(
        &mut self,
        hashes: &[B256],
        status: OrderStatus,
    ) -> Result<(), StorageError> {
        if hashes.is_empty() {
            return Ok(());
        }
        let hashes: Vec<Vec<u8>> = hashes.iter().map(|hash| hash.to_vec()).collect();
        // Lock in hash order, like `persist_settlement` and `cancel_orders`, before updating.
        let locked: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT order_hash FROM orders WHERE chain_id=$1 AND exchange=$2 AND order_hash = ANY($3) \
             AND status='live' ORDER BY order_hash FOR UPDATE",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&hashes)
        .fetch_all(&mut *self.tx)
        .await?;
        if locked.is_empty() {
            return Ok(());
        }
        sqlx::query(
            "UPDATE orders SET status=$4 WHERE chain_id=$1 AND exchange=$2 AND order_hash = ANY($3) AND status='live'",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&locked)
        .bind(status.as_str())
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Record a signed backstop permit as `issued` in this guard's transaction, so it commits
    /// atomically with the order it belongs to. An `issued` or `consumed` permit already
    /// recorded for the same pool, trader, and nonce is [`StorageError::PermitConflict`]; the
    /// transaction stays usable. An `expired` one is superseded, since its nonce was never
    /// consumed on the pool.
    pub async fn insert_permit(
        &mut self,
        permit: &super::NewPermit,
        now: u64,
    ) -> Result<(), StorageError> {
        super::backstop::insert_permit(&mut *self.tx, &self.chain_id, permit, now).await
    }

    /// The trader's outstanding (`issued`) backstop permit on `pool`, read under the chain
    /// lock so one recorded by a concurrent admission is seen before a second is signed.
    pub async fn outstanding_permit(
        &mut self,
        pool: Address,
        trader: Address,
    ) -> Result<Option<super::PermitRecord>, StorageError> {
        super::backstop::outstanding_permit(&mut *self.tx, &self.chain_id, pool, trader).await
    }

    /// Commit every write made through this guard and release the chain lock.
    pub async fn commit(self) -> Result<(), StorageError> {
        self.tx.commit().await?;
        Ok(())
    }

    async fn set_status(
        &mut self,
        hash: B256,
        from: OrderStatus,
        to: OrderStatus,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "UPDATE orders SET status=$4 WHERE chain_id=$1 AND exchange=$2 AND order_hash=$3 AND status=$5",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(hash.as_slice())
        .bind(to.as_str())
        .bind(from.as_str())
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }
}

/// Columns needed to decode a [`SettlementRecord`] from `settlements` aliased as `s`.
/// `status` is the authoritative lifecycle state; the copy inside `record` is only kept for
/// older readers.
const SETTLEMENT_COLUMNS: &str = "s.sequence, s.status, s.record, s.raw_transaction";

/// Confirmation time of a settlement row `s` in Unix seconds: `confirmed_at`, falling back to
/// `committed_at` (and zero) for legacy rows that never recorded it.
const CONFIRMED_AT: &str = "COALESCE((s.record->>'confirmed_at')::BIGINT, \
     (s.record->>'committed_at')::BIGINT, 0)";

/// Predicate selecting the settlement (aliased `s`) that owns the envelope hash bound as
/// `$3`: the current hash, or any attempt recorded in `settlement_envelopes`.
const BY_ENVELOPE_HASH: &str = "(s.transaction_hash=$3 OR EXISTS (SELECT 1 FROM settlement_envelopes e \
     WHERE e.settlement_id = s.sequence AND e.transaction_hash=$3))";

const UNACCEPTED_ORDER: SettlementConflict =
    SettlementConflict::OrderUnavailable("settlement references an unaccepted order");
const RESERVED_ORDER_MISSING: SettlementConflict =
    SettlementConflict::Internal("reserved order disappeared before finalization");
const OTHER_EXCHANGE_BUSY: SettlementConflict =
    SettlementConflict::OperatorBusy("operator has an unmined transaction for another Exchange");

/// Whether an order row may take on a new reservation at operator clock `now`. Only a live,
/// unexpired order qualifies: a `matched` row is fully committed by another settlement, and
/// the terminal states can never settle. The expiration check matters because
/// [`OrderBookStorage::expire_orders`] runs outside the chain lock, so a `live` row may be
/// past its expiration when the settlement is prepared.
fn reservable(status: OrderStatus, expiration: Option<u64>, now: u64) -> Result<(), StorageError> {
    let detail = match status {
        OrderStatus::Live if expiration.is_some_and(|expiration| expiration <= now) => {
            "settlement references an expired order"
        }
        OrderStatus::Live => return Ok(()),
        OrderStatus::Matched => "settlement references an order already fully matched",
        OrderStatus::Cancelled => "settlement references a cancelled order",
        OrderStatus::Expired => "settlement references an expired order",
        OrderStatus::Invalid => "settlement references an invalid order",
    };
    Err(SettlementConflict::OrderNotReservable(detail).into())
}

/// Asset quantity of `owner` reserved by pending or mined settlements anywhere on the chain.
/// Shared by the pool-level and guard-level readers so both answer the same question.
async fn reserved_asset<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    chain_id: &str,
    owner: Address,
    token: Address,
    token_id: Option<U256>,
) -> Result<U256, StorageError> {
    let token_id = token_id.map(|value| value.to_be_bytes::<32>().to_vec()).unwrap_or_default();
    let reserved: String = sqlx::query_scalar(&format!(
        "SELECT COALESCE(SUM(r.amount),0)::text FROM settlement_asset_reservations r \
         JOIN settlements s ON s.sequence=r.settlement_id \
         WHERE s.chain_id=$1 AND s.status IN ({UNRESOLVED}) AND r.owner=$2 AND r.token=$3 AND r.token_id=$4"
    ))
    .bind(chain_id)
    .bind(owner.as_slice())
    .bind(token.as_slice())
    .bind(token_id)
    .fetch_one(executor)
    .await?;
    parse_amount(&reserved)
}

/// Asset quantity `owner` has committed: reservations held by unresolved settlements on
/// the chain plus, when `strict`, the live unexpired `remaining` of the owner's orders on
/// `exchange` that give the asset. Shared by the pool-level and guard-level readers so both
/// answer the same question. See [`SettlementGuard::committed_asset`].
#[expect(clippy::too_many_arguments, reason = "one asset key plus the clock and mode")]
async fn committed_asset<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    chain_id: &str,
    exchange: Address,
    owner: Address,
    token: Address,
    token_id: Option<U256>,
    now: u64,
    strict: bool,
) -> Result<U256, StorageError> {
    if !strict {
        return reserved_asset(executor, chain_id, owner, token, token_id).await;
    }
    // The live half keys on the asset's shape: collateral is given by buys, a position by
    // sells of that token id. The `orders_maker_live` partial index serves both.
    let (side, position) = match token_id {
        None => ("buy", None),
        Some(id) => ("sell", Some(id.to_be_bytes::<32>().to_vec())),
    };
    let reserved_id = position.clone().unwrap_or_default();
    let committed: String = sqlx::query_scalar(&format!(
        "SELECT (COALESCE((SELECT SUM(GREATEST(o.remaining_at_validation - o.settled_amount - o.slack_amount \
            - COALESCE((SELECT SUM(r.amount + r.slack) FROM settlement_order_reservations r \
                JOIN settlements s ON s.sequence = r.settlement_id \
                WHERE r.order_hash = o.order_hash AND s.chain_id = o.chain_id AND s.exchange = o.exchange \
                AND s.status IN ({UNRESOLVED})), 0), 0)) \
            FROM orders o WHERE o.chain_id=$1 AND o.exchange=$5 AND o.maker=$2 AND o.status='live' \
            AND (o.expiration IS NULL OR o.expiration > $6) AND o.side=$7 \
            AND ($8::bytea IS NULL OR o.token_id = $8)), 0) \
         + COALESCE((SELECT SUM(r.amount) FROM settlement_asset_reservations r \
            JOIN settlements s ON s.sequence=r.settlement_id \
            WHERE s.chain_id=$1 AND s.status IN ({UNRESOLVED}) AND r.owner=$2 AND r.token=$3 AND r.token_id=$4), 0))::text"
    ))
    .bind(chain_id)
    .bind(owner.as_slice())
    .bind(token.as_slice())
    .bind(reserved_id)
    .bind(exchange.as_slice())
    .bind(clock(now))
    .bind(side)
    .bind(position)
    .fetch_one(executor)
    .await?;
    parse_amount(&committed)
}

/// Write the record's lifecycle state and current envelope (hash and bytes) back to its row.
async fn update_settlement(
    tx: &mut Transaction<'static, Postgres>,
    record: &SettlementRecord,
) -> Result<(), StorageError> {
    sqlx::query(
        "UPDATE settlements SET status=$2, record=$3, transaction_hash=$4, raw_transaction=$5 WHERE sequence=$1",
    )
    .bind(record.sequence)
    .bind(record.status.as_str())
    .bind(Json(record))
    .bind(record.transaction_hash.as_slice())
    .bind(record.raw_transaction.as_ref())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Insert one envelope row for `settlement_id`.
async fn insert_envelope(
    tx: &mut Transaction<'static, Postgres>,
    settlement_id: i64,
    attempt: u32,
    transaction_hash: B256,
    raw_transaction: &[u8],
    fees: SettlementFees,
    created_at: u64,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO settlement_envelopes (settlement_id, attempt, transaction_hash, raw_transaction, \
         max_fee_per_gas, max_priority_fee_per_gas, gas_limit, created_at) \
         VALUES ($1, $2, $3, $4, $5::text::numeric, $6::text::numeric, $7, $8)",
    )
    .bind(settlement_id)
    .bind(i32::try_from(attempt).map_err(|_| SettlementConflict::Internal("envelope attempt exceeds int"))?)
    .bind(transaction_hash.as_slice())
    .bind(raw_transaction)
    .bind(fees.max_fee_per_gas.to_string())
    .bind(fees.max_priority_fee_per_gas.to_string())
    .bind(i64::try_from(fees.gas_limit).map_err(|_| SettlementConflict::Internal("gas limit exceeds bigint"))?)
    .bind(clock(created_at))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Make the envelope with `transaction_hash` the record's current one, when it differs. The
/// chain decides which envelope is included; the record follows that evidence.
async fn select_envelope(
    tx: &mut Transaction<'static, Postgres>,
    record: &mut SettlementRecord,
    transaction_hash: B256,
) -> Result<(), StorageError> {
    if record.transaction_hash == transaction_hash {
        return Ok(());
    }
    let row = sqlx::query(
        "SELECT attempt, raw_transaction, max_fee_per_gas::text AS max_fee_per_gas, \
         max_priority_fee_per_gas::text AS max_priority_fee_per_gas, gas_limit \
         FROM settlement_envelopes WHERE settlement_id=$1 AND transaction_hash=$2",
    )
    .bind(record.sequence)
    .bind(transaction_hash.as_slice())
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StorageError::SettlementNotFound)?;
    record.transaction_hash = transaction_hash;
    record.raw_transaction = row.try_get::<Vec<u8>, _>("raw_transaction")?.into();
    record.attempt = u32::try_from(row.try_get::<i32, _>("attempt")?)
        .map_err(|_| decode_error("stored envelope attempt is negative"))?;
    record.fees = decode_fees(&row)?;
    Ok(())
}

fn decode_fees(row: &sqlx::postgres::PgRow) -> Result<SettlementFees, StorageError> {
    let wei = |column: &str| -> Result<u128, StorageError> {
        let value: String = row.try_get(column)?;
        value.parse().map_err(|_| decode_error("stored fee is outside uint128"))
    };
    Ok(SettlementFees {
        max_fee_per_gas: wei("max_fee_per_gas")?,
        max_priority_fee_per_gas: wei("max_priority_fee_per_gas")?,
        gas_limit: unsigned(row.try_get("gas_limit")?, "stored gas limit is negative")?,
    })
}

fn decode_envelope(row: sqlx::postgres::PgRow) -> Result<Envelope, StorageError> {
    Ok(Envelope {
        attempt: u32::try_from(row.try_get::<i32, _>("attempt")?)
            .map_err(|_| decode_error("stored envelope attempt is negative"))?,
        transaction_hash: B256::from_slice(&row.try_get::<Vec<u8>, _>("transaction_hash")?),
        raw_transaction: row.try_get::<Vec<u8>, _>("raw_transaction")?.into(),
        fees: decode_fees(&row)?,
        created_at: unsigned(row.try_get("created_at")?, "stored created_at is negative")?,
        broadcast_attempts: u32::try_from(row.try_get::<i32, _>("broadcast_attempts")?)
            .map_err(|_| decode_error("stored broadcast count is negative"))?,
        last_broadcast_at: row
            .try_get::<Option<i64>, _>("last_broadcast_at")?
            .map(|at| unsigned(at, "stored last_broadcast_at is negative"))
            .transpose()?,
    })
}

async fn lock(tx: &mut Transaction<'_, Postgres>, chain_id: &str) -> Result<(), StorageError> {
    // Hold this from before chain reads through reservation commit or finalization.
    // A finalization cannot release reservations while another preparation uses an old balance.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("settlement:chain:{chain_id}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Sum `amount` into `values[key]` and tighten its availability. `exceeded` is returned when
/// the aggregate outgrows the smallest availability seen for the key.
fn aggregate<K: Ord>(
    values: &mut BTreeMap<K, (U256, U256)>,
    key: K,
    amount: U256,
    available: U256,
    exceeded: SettlementConflict,
) -> Result<(), StorageError> {
    if amount.is_zero() {
        return Err(SettlementConflict::PlanMismatch("reservation amount must be positive").into());
    }
    let value = values.entry(key).or_insert((U256::ZERO, available));
    value.0 = value
        .0
        .checked_add(amount)
        .ok_or(SettlementConflict::PlanMismatch("reservation amount overflow"))?;
    value.1 = value.1.min(available);
    if value.0 > value.1 {
        return Err(exceeded.into());
    }
    Ok(())
}

fn add_amount(
    values: &mut BTreeMap<B256, U256>,
    id: B256,
    amount: U256,
) -> Result<(), StorageError> {
    let value = values.entry(id).or_default();
    *value = value
        .checked_add(amount)
        .ok_or(SettlementConflict::PlanMismatch("plan quantity overflow"))?;
    Ok(())
}

fn decode(row: sqlx::postgres::PgRow) -> Result<SettlementRecord, StorageError> {
    let mut record = row.try_get::<Json<SettlementRecord>, _>("record")?.0;
    record.sequence = row.try_get("sequence")?;
    record.status = SettlementStatus::parse(&row.try_get::<String, _>("status")?)
        .ok_or_else(|| decode_error("unknown stored settlement status"))?;
    record.raw_transaction = row.try_get::<Vec<u8>, _>("raw_transaction")?.into();
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_live_unexpired_orders_are_reservable() {
        assert!(reservable(OrderStatus::Live, None, 100).is_ok());
        assert!(reservable(OrderStatus::Live, Some(101), 100).is_ok());
        for (status, expiration, detail) in [
            (OrderStatus::Live, Some(100), "settlement references an expired order"),
            (OrderStatus::Live, Some(99), "settlement references an expired order"),
            (OrderStatus::Matched, None, "settlement references an order already fully matched"),
            (OrderStatus::Cancelled, None, "settlement references a cancelled order"),
            (OrderStatus::Expired, None, "settlement references an expired order"),
            (OrderStatus::Invalid, Some(200), "settlement references an invalid order"),
        ] {
            match reservable(status, expiration, 100) {
                Err(StorageError::SettlementConflict(SettlementConflict::OrderNotReservable(
                    reason,
                ))) => assert_eq!(reason, detail, "{status:?}"),
                other => panic!("{status:?} at {expiration:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn settlement_status_round_trips_through_column_values() {
        for status in [
            SettlementStatus::Pending,
            SettlementStatus::Retrying,
            SettlementStatus::Mined,
            SettlementStatus::Confirmed,
            SettlementStatus::Reverted,
        ] {
            assert_eq!(SettlementStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(SettlementStatus::parse("finalized"), None);
        assert!(SettlementStatus::Pending.is_unmined());
        assert!(SettlementStatus::Retrying.is_unmined());
        assert!(!SettlementStatus::Mined.is_unmined());
        assert_eq!(SettlementStatus::unmined_for(0), SettlementStatus::Pending);
        assert_eq!(SettlementStatus::unmined_for(3), SettlementStatus::Retrying);
    }

    #[test]
    fn fees_decode_from_signed_bytes_or_default() {
        assert_eq!(SettlementFees::from_raw(&[7; 40]), SettlementFees::default());
        let a = SettlementFees { max_fee_per_gas: 10, max_priority_fee_per_gas: 1, gas_limit: 5 };
        let b = SettlementFees { max_fee_per_gas: 4, max_priority_fee_per_gas: 3, gas_limit: 9 };
        assert_eq!(
            a.max(b),
            SettlementFees { max_fee_per_gas: 10, max_priority_fee_per_gas: 3, gas_limit: 9 }
        );
    }
}
