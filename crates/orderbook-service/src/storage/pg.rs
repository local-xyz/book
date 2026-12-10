use std::{str::FromStr, time::Duration};

use alloy_primitives::{Address, B256, U256};
use sqlx::{
    Connection, PgConnection, PgPool, Postgres, QueryBuilder, Row, postgres::PgConnectOptions,
    types::Json,
};

use super::{OrderFilter, OrderRecord, Page, StorageError, StoredOrder};
use crate::types::rpc::{NotCancelledReason, OrderStatus};

/// Columns needed to decode a [`StoredOrder`] from the `orders` table aliased as `o`.
/// Reservations exist only for unresolved settlements; the status predicate is defensive.
/// `pending_amount` and `pending_slack` are summed from the same reservation rows.
pub(super) const ORDER_COLUMNS: &str = "o.sequence, o.record, o.status, \
    o.settled_amount::text AS settled_amount, \
    o.slack_amount::text AS slack_amount, \
    COALESCE((SELECT SUM(r.amount) FROM settlement_order_reservations r \
        JOIN settlements s ON s.sequence = r.settlement_id \
        WHERE s.chain_id = o.chain_id AND s.exchange = o.exchange \
        AND s.status IN ('pending', 'retrying', 'mined') AND r.order_hash = o.order_hash), 0)::text \
    AS pending_amount, \
    COALESCE((SELECT SUM(r.slack) FROM settlement_order_reservations r \
        JOIN settlements s ON s.sequence = r.settlement_id \
        WHERE s.chain_id = o.chain_id AND s.exchange = o.exchange \
        AND s.status IN ('pending', 'retrying', 'mined') AND r.order_hash = o.order_hash), 0)::text \
    AS pending_slack";

/// Live order count and last event sequence, read together by
/// [`OrderBookStorage::book_counts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BookCounts {
    /// Number of live orders.
    pub orders: u64,
    /// Highest event sequence across orders and settlements; zero when empty.
    pub sequence: u64,
}

/// Cloneable PostgreSQL handle scoped to one chain and Exchange.
#[derive(Debug, Clone)]
pub struct OrderBookStorage {
    pub(super) pool: PgPool,
    pub(super) chain_id: String,
    pub(super) exchange: Address,
    /// Unmined settlements the operator may hold at once; `persist_settlement` refuses
    /// to commit beyond it. One (the default) serializes settlements.
    pub(super) max_unmined: u32,
}

impl OrderBookStorage {
    /// Connect and migrate the dedicated orderbook schema before serving requests.
    /// `pool_size` bounds concurrent connections; acquisition waits at most five seconds.
    pub async fn connect(
        url: &str,
        chain_id: u64,
        exchange: Address,
        pool_size: u32,
    ) -> Result<Self, StorageError> {
        let options = PgConnectOptions::from_str(url)?;
        let mut connection = PgConnection::connect_with(&options).await?;
        let mut tx = connection.begin().await?;
        // Serialize schema creation across service instances. Migration locking remains SQLx's job.
        sqlx::query("SELECT pg_advisory_xact_lock(715082046112)").execute(&mut *tx).await?;
        sqlx::query("CREATE SCHEMA IF NOT EXISTS orderbook").execute(&mut *tx).await?;
        tx.commit().await?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(pool_size.max(1))
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options.options([("search_path", "orderbook")]))
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let storage = Self { pool, chain_id: chain_id.to_string(), exchange, max_unmined: 1 };
        let filled = storage.backfill_trade_ids().await?;
        if filled > 0 {
            tracing::info!(filled, "backfilled settlement trade ids");
        }
        Ok(storage)
    }

    /// Allow up to `max_unmined` unmined settlements per operator on the chain when
    /// committing through [`SettlementGuard::persist_settlement`](super::SettlementGuard).
    /// Zero is treated as one.
    pub fn with_max_unmined(mut self, max_unmined: u32) -> Self {
        self.max_unmined = max_unmined.max(1);
        self
    }

    /// Read one accepted order by hash.
    pub async fn get(&self, id: B256) -> Result<Option<StoredOrder>, StorageError> {
        let row = sqlx::query(&format!(
            "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id=$1 AND o.exchange=$2 AND o.order_hash=$3"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(id.as_slice())
        .fetch_optional(&self.pool)
        .await?;
        row.map(decode).transpose()
    }

    /// Page through accepted orders. `now` resolves live orders past their expiration.
    pub async fn list_orders(
        &self,
        filter: &OrderFilter,
        page: &Page,
        now: u64,
    ) -> Result<Vec<StoredOrder>, StorageError> {
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id = "
        ));
        query
            .push_bind(&self.chain_id)
            .push(" AND o.exchange = ")
            .push_bind(self.exchange.to_vec());
        if let Some(condition) = filter.condition {
            query.push(" AND o.condition_id = ").push_bind(condition.0.to_vec());
        }
        if let Some(maker) = filter.maker {
            query.push(" AND o.maker = ").push_bind(maker.to_vec());
        }
        let now = clock(now);
        match filter.status {
            Some(OrderStatus::Live) => {
                query
                    .push(" AND o.status = 'live' AND (o.expiration IS NULL OR o.expiration > ")
                    .push_bind(now)
                    .push(")");
            }
            Some(OrderStatus::Expired) => {
                query
                    .push(" AND (o.status = 'expired' OR (o.status = 'live' AND o.expiration <= ")
                    .push_bind(now)
                    .push("))");
            }
            Some(status) => {
                query.push(" AND o.status = ").push_bind(status.as_str());
            }
            None => {}
        }
        paginate(&mut query, "o.sequence", page);
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.into_iter().map(decode).collect()
    }

    /// Live, unexpired orders in one condition in arrival order, for book aggregation.
    pub async fn live_orders(
        &self,
        condition: book_types::ConditionId,
        now: u64,
        limit: usize,
    ) -> Result<Vec<StoredOrder>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id=$1 AND o.exchange=$2 AND o.condition_id=$3 \
             AND o.status='live' AND (o.expiration IS NULL OR o.expiration > $4) ORDER BY o.sequence LIMIT $5"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(condition.0.as_slice())
        .bind(clock(now))
        .bind(bound(limit)?)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(decode).collect()
    }

    /// Number of orders stored as live, including those past their expiration.
    pub async fn live_count(&self) -> Result<u64, StorageError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM orders WHERE chain_id=$1 AND exchange=$2 AND status='live'",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .fetch_one(&self.pool)
        .await?;
        unsigned(count, "live order count is negative")
    }

    /// Live order count and highest event sequence in one round trip, for `orderbook_health` reporting.
    pub async fn book_counts(&self) -> Result<BookCounts, StorageError> {
        let row = sqlx::query(
            "SELECT (SELECT count(*) FROM orders WHERE chain_id=$1 AND exchange=$2 AND status='live') AS orders, \
             GREATEST( \
                COALESCE((SELECT MAX(sequence) FROM orders WHERE chain_id=$1 AND exchange=$2), 0), \
                COALESCE((SELECT MAX(sequence) FROM settlements WHERE chain_id=$1 AND exchange=$2), 0)) AS sequence",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .fetch_one(&self.pool)
        .await?;
        Ok(BookCounts {
            orders: unsigned(row.try_get("orders")?, "live order count is negative")?,
            sequence: unsigned(row.try_get("sequence")?, "event sequence is negative")?,
        })
    }

    /// Highest event sequence across orders and settlements; zero when empty.
    pub async fn last_sequence(&self) -> Result<u64, StorageError> {
        let last: i64 = sqlx::query_scalar(
            "SELECT GREATEST( \
                COALESCE((SELECT MAX(sequence) FROM orders WHERE chain_id=$1 AND exchange=$2), 0), \
                COALESCE((SELECT MAX(sequence) FROM settlements WHERE chain_id=$1 AND exchange=$2), 0))",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .fetch_one(&self.pool)
        .await?;
        unsigned(last, "event sequence is negative")
    }

    /// Persist expiration for live orders whose expiration is at or before `now`.
    pub async fn expire_orders(&self, now: u64) -> Result<u64, StorageError> {
        let mut tx = self.pool.begin().await?;
        // Lock in hash order, like every other multi-row order write, before updating.
        let hashes: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT order_hash FROM orders WHERE chain_id=$1 AND exchange=$2 AND status='live' AND expiration <= $3 \
             ORDER BY order_hash FOR UPDATE",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(clock(now))
        .fetch_all(&mut *tx)
        .await?;
        if hashes.is_empty() {
            tx.commit().await?;
            return Ok(0);
        }
        let updated = sqlx::query(
            "UPDATE orders SET status='expired' WHERE chain_id=$1 AND exchange=$2 AND order_hash = ANY($3) \
             AND status='live' AND expiration <= $4",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&hashes)
        .bind(clock(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected())
    }

    /// [`Self::cancel_orders_at`] with the tombstone clock read from the system time.
    /// Prefer `cancel_orders_at` with the request's pinned clock.
    pub async fn cancel_orders(
        &self,
        maker: Address,
        hashes: &[B256],
    ) -> Result<(Vec<StoredOrder>, Vec<(B256, NotCancelledReason)>), StorageError> {
        self.cancel_orders_at(maker, hashes, unix_now()).await
    }

    /// Cancel named orders for `maker` at operator clock `now`. Live, expired, and invalid
    /// orders are cancellable; every other requested hash is reported with the reason it
    /// was left unchanged.
    ///
    /// A hash this book has never accepted is reported [`NotCancelledReason::Unknown`] and,
    /// in the same transaction, recorded as a tombstone bound to `maker` (see
    /// [`Self::tombstoned`]), so a later submission of that order by anyone is refused.
    /// Repeating the cancel reports `Unknown` again and leaves the first tombstone in place.
    pub async fn cancel_orders_at(
        &self,
        maker: Address,
        hashes: &[B256],
        now: u64,
    ) -> Result<(Vec<StoredOrder>, Vec<(B256, NotCancelledReason)>), StorageError> {
        let mut tx = self.pool.begin().await?;
        let requested: Vec<Vec<u8>> = hashes.iter().map(|hash| hash.to_vec()).collect();
        // Lock in hash order, the same order `persist_settlement` uses, so the two never
        // deadlock on overlapping order sets.
        let rows = sqlx::query(
            "SELECT order_hash, maker, status FROM orders WHERE chain_id=$1 AND exchange=$2 AND order_hash = ANY($3) \
             ORDER BY order_hash FOR UPDATE",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&requested)
        .fetch_all(&mut *tx)
        .await?;
        let mut found = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let hash = B256::from_slice(&row.try_get::<Vec<u8>, _>("order_hash")?);
            let owner = row.try_get::<Option<Vec<u8>>, _>("maker")?;
            let status = parse_status(&row.try_get::<String, _>("status")?)?;
            found.insert(hash, (owner, status));
        }
        let mut cancel = Vec::new();
        let mut unknown = Vec::new();
        let mut unchanged = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for hash in hashes {
            if !seen.insert(*hash) {
                continue;
            }
            match found.get(hash) {
                None => {
                    unknown.push(hash.to_vec());
                    unchanged.push((*hash, NotCancelledReason::Unknown));
                }
                Some((owner, _)) if owner.as_deref() != Some(maker.as_slice()) => {
                    unchanged.push((*hash, NotCancelledReason::NotMaker));
                }
                Some((_, OrderStatus::Matched)) => {
                    unchanged.push((*hash, NotCancelledReason::Matched));
                }
                Some((_, OrderStatus::Cancelled)) => {
                    unchanged.push((*hash, NotCancelledReason::Cancelled));
                }
                Some((_, OrderStatus::Live | OrderStatus::Expired | OrderStatus::Invalid)) => {
                    cancel.push(hash.to_vec());
                }
            }
        }
        let cancelled = if cancel.is_empty() {
            Vec::new()
        } else {
            sqlx::query(
                "UPDATE orders SET status='cancelled' WHERE chain_id=$1 AND exchange=$2 AND order_hash = ANY($3)",
            )
            .bind(&self.chain_id)
            .bind(self.exchange.as_slice())
            .bind(&cancel)
            .execute(&mut *tx)
            .await?;
            let rows = sqlx::query(&format!(
                "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id=$1 AND o.exchange=$2 AND o.order_hash = ANY($3) ORDER BY o.sequence"
            ))
            .bind(&self.chain_id)
            .bind(self.exchange.as_slice())
            .bind(&cancel)
            .fetch_all(&mut *tx)
            .await?;
            rows.into_iter().map(decode).collect::<Result<Vec<_>, _>>()?
        };
        if !unknown.is_empty() {
            sqlx::query(
                "INSERT INTO order_tombstones (chain_id, exchange, order_hash, maker, recorded_at) \
                 SELECT $1, $2, unnest($3::bytea[]), $4, $5 ON CONFLICT DO NOTHING",
            )
            .bind(&self.chain_id)
            .bind(self.exchange.as_slice())
            .bind(&unknown)
            .bind(maker.as_slice())
            .bind(clock(now))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok((cancelled, unchanged))
    }

    /// Whether `maker` signed a cancel naming `hash` before this book ever accepted it
    /// (recorded by [`Self::cancel_orders_at`]). Read from the pool without the chain lock;
    /// admission must re-check through [`SettlementGuard::tombstoned`](super::SettlementGuard).
    pub async fn tombstoned(&self, hash: B256, maker: Address) -> Result<bool, StorageError> {
        tombstoned(&self.pool, &self.chain_id, self.exchange, hash, maker).await
    }

    /// Cancel every live order of `maker` accepted at or before `received_at_or_before`,
    /// optionally within one condition. Returns the cancelled orders in sequence order.
    pub async fn cancel_all(
        &self,
        maker: Address,
        condition: Option<book_types::ConditionId>,
        received_at_or_before: u64,
    ) -> Result<Vec<StoredOrder>, StorageError> {
        let mut tx = self.pool.begin().await?;
        // Lock in hash order, like every other multi-row order write, before updating.
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT order_hash FROM orders WHERE status='live' AND chain_id = ",
        );
        query
            .push_bind(&self.chain_id)
            .push(" AND exchange = ")
            .push_bind(self.exchange.to_vec())
            .push(" AND maker = ")
            .push_bind(maker.to_vec())
            .push(" AND COALESCE((record->>'received_at')::bigint, 0) <= ")
            .push_bind(clock(received_at_or_before));
        if let Some(condition) = condition {
            query.push(" AND condition_id = ").push_bind(condition.0.to_vec());
        }
        query.push(" ORDER BY order_hash FOR UPDATE");
        let locked: Vec<Vec<u8>> = query
            .build()
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(|row| row.try_get("order_hash"))
            .collect::<Result<_, _>>()?;
        if locked.is_empty() {
            tx.commit().await?;
            return Ok(Vec::new());
        }
        let hashes: Vec<Vec<u8>> = sqlx::query_scalar(
            "UPDATE orders SET status='cancelled' WHERE chain_id=$1 AND exchange=$2 AND order_hash = ANY($3) \
             AND status='live' RETURNING order_hash",
        )
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&locked)
        .fetch_all(&mut *tx)
        .await?;
        if hashes.is_empty() {
            tx.commit().await?;
            return Ok(Vec::new());
        }
        let rows = sqlx::query(&format!(
            "SELECT {ORDER_COLUMNS} FROM orders o WHERE o.chain_id=$1 AND o.exchange=$2 AND o.order_hash = ANY($3) ORDER BY o.sequence"
        ))
        .bind(&self.chain_id)
        .bind(self.exchange.as_slice())
        .bind(&hashes)
        .fetch_all(&mut *tx)
        .await?;
        let cancelled = rows.into_iter().map(decode).collect::<Result<Vec<_>, _>>()?;
        tx.commit().await?;
        Ok(cancelled)
    }
}

/// Whether a tombstone for `hash` bound to `maker` exists on this chain and Exchange.
/// Shared by the pool-level and guard-level readers so both answer the same question.
pub(super) async fn tombstoned<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    chain_id: &str,
    exchange: Address,
    hash: B256,
    maker: Address,
) -> Result<bool, StorageError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM order_tombstones WHERE chain_id=$1 AND exchange=$2 AND order_hash=$3 AND maker=$4)",
    )
    .bind(chain_id)
    .bind(exchange.as_slice())
    .bind(hash.as_slice())
    .bind(maker.as_slice())
    .fetch_one(executor)
    .await?)
}

/// Current Unix time in seconds; zero if the system clock precedes the epoch.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Append the cursor, ordering, and limit of `page` keyed on `column`.
pub(super) fn paginate(query: &mut QueryBuilder<'_, Postgres>, column: &str, page: &Page) {
    if let Some(index) = page.index {
        query.push(format!(" AND {column} {} ", if page.ascending { ">" } else { "<" }));
        query.push_bind(index);
    }
    query
        .push(format!(" ORDER BY {column} {} LIMIT ", if page.ascending { "ASC" } else { "DESC" }));
    query.push_bind(page.limit.max(0));
}

/// Unix seconds as a `BIGINT` bind; clocks past `i64::MAX` saturate.
pub(super) fn clock(seconds: u64) -> i64 {
    seconds.try_into().unwrap_or(i64::MAX)
}

/// A row limit as a `BIGINT` bind. Limits are configuration, so one past `i64::MAX` is a
/// caller error rather than something to clamp silently.
pub(super) fn bound(limit: usize) -> Result<i64, StorageError> {
    i64::try_from(limit)
        .map_err(|_| StorageError::Database(sqlx::Error::Encode("limit exceeds bigint".into())))
}

/// A stored count or sequence as `u64`; negative values are corruption, not zero.
pub(super) fn unsigned(value: i64, message: &str) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| decode_error(message))
}

pub(super) fn decode(row: sqlx::postgres::PgRow) -> Result<StoredOrder, StorageError> {
    Ok(StoredOrder {
        sequence: row.try_get("sequence")?,
        settled_amount: parse_amount(&row.try_get::<String, _>("settled_amount")?)?,
        pending_amount: parse_amount(&row.try_get::<String, _>("pending_amount")?)?,
        slack_amount: parse_amount(&row.try_get::<String, _>("slack_amount")?)?,
        pending_slack: parse_amount(&row.try_get::<String, _>("pending_slack")?)?,
        status: parse_status(&row.try_get::<String, _>("status")?)?,
        record: row.try_get::<Json<OrderRecord>, _>("record")?.0,
    })
}

pub(super) fn parse_status(value: &str) -> Result<OrderStatus, StorageError> {
    OrderStatus::parse(value).ok_or_else(|| decode_error("unknown stored order status"))
}

pub(super) fn parse_amount(value: &str) -> Result<U256, StorageError> {
    U256::from_str_radix(value, 10).map_err(|_| decode_error("stored quantity is outside uint256"))
}

pub(super) fn decode_error(message: &str) -> StorageError {
    StorageError::Database(sqlx::Error::Decode(message.into()))
}
