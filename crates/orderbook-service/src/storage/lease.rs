//! Exclusive ownership of recovery for one chain and Exchange.
//!
//! Several service instances may share a database. The recovery worker rebroadcasts and
//! fee-bumps operator transactions, and two instances doing that from the same snapshot
//! would race: both bump, both broadcast, and the chain or the pool picks one. A
//! PostgreSQL session-level advisory lock on a dedicated connection makes one instance the
//! owner. The lock lives exactly as long as that connection, so a crashed or partitioned
//! owner loses it as soon as the server notices, and no heartbeat column is needed.

use alloy_primitives::Address;
use sqlx::{Connection, Postgres, pool::PoolConnection};

use super::{OrderBookStorage, StorageError};

/// Held while this instance owns recovery for its chain and Exchange. Drop or
/// [`release`](Self::release) it to let another instance take over.
///
/// Dropping without releasing detaches the connection from the pool and closes it, which
/// releases the lock on the server. Use `release` on an orderly shutdown so the connection
/// can be reused instead.
pub struct RecoveryLease {
    connection: Option<PoolConnection<Postgres>>,
    key: String,
}

impl std::fmt::Debug for RecoveryLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoveryLease")
            .field("key", &self.key)
            .field("held", &self.connection.is_some())
            .finish()
    }
}

impl RecoveryLease {
    /// Confirm the lock is still held: the connection must answer. A failure means the
    /// session, and with it the lock, is gone; the caller should drop this lease and try
    /// to acquire a new one.
    pub async fn check(&mut self) -> Result<(), StorageError> {
        let connection =
            self.connection.as_mut().ok_or(StorageError::Database(sqlx::Error::PoolClosed))?;
        connection.ping().await?;
        Ok(())
    }

    /// Give the lock back and return the connection to the pool. A failure still drops the
    /// connection, so the lock is released either way.
    pub async fn release(mut self) -> Result<(), StorageError> {
        let Some(mut connection) = self.connection.take() else {
            return Ok(());
        };
        let released =
            sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
                .bind(&self.key)
                .fetch_one(&mut *connection)
                .await;
        match released {
            Ok(_) => Ok(()),
            Err(error) => {
                drop(connection.detach());
                Err(error.into())
            }
        }
    }
}

impl Drop for RecoveryLease {
    fn drop(&mut self) {
        // Returning the connection to the pool would carry the lock with it. Closing the
        // session is the only way to release a session lock without a round trip.
        if let Some(connection) = self.connection.take() {
            drop(connection.detach());
        }
    }
}

impl OrderBookStorage {
    /// Try to become the recovery owner for this chain and Exchange. `None` means another
    /// session holds the lease; the caller should skip its pass and try again later.
    pub async fn try_lock_recovery(&self) -> Result<Option<RecoveryLease>, StorageError> {
        let key = recovery_key(&self.chain_id, self.exchange);
        let mut connection = self.pool.acquire().await?;
        let acquired =
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
                .bind(&key)
                .fetch_one(&mut *connection)
                .await;
        match acquired {
            Ok(acquired) => {
                Ok(acquired.then_some(RecoveryLease { connection: Some(connection), key }))
            }
            Err(error) => {
                // The server may have granted the lock before the reply was lost. Closing the
                // session is the only way to be sure a pooled connection does not keep it.
                drop(connection.detach());
                Err(error.into())
            }
        }
    }
}

fn recovery_key(chain_id: &str, exchange: Address) -> String {
    format!("recovery:{chain_id}:{exchange}")
}
