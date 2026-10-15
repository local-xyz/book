//! Transport-independent quote execution and bounded worker ownership.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use alloy_primitives::U256;
use book_core::{Engine, Error as EngineError};
use book_types::{Plan, RestingOrder};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{Config, Error};

/// Quote execution failure, classified independently of a wire protocol.
#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    /// The caller supplied unsupported or inconsistent input.
    #[error("{0}")]
    InvalidInput(String),
    /// All matching permits are in use.
    #[error("Quote capacity reached")]
    Capacity,
    /// Shutdown has begun.
    #[error("Quote service is shutting down")]
    ShuttingDown,
    /// The engine violated an invariant or the matching dependency failed.
    #[error("{0}")]
    Internal(#[source] EngineError),
    /// A blocking job failed to complete normally.
    #[error("{0}")]
    Worker(#[from] tokio::task::JoinError),
}

impl From<EngineError> for QuoteError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::InvalidOrder(_)
            | EngineError::WrongCondition
            | EngineError::DuplicateOrder => Self::InvalidInput(error.to_string()),
            _ => Self::Internal(error),
        }
    }
}

/// Approximate, process-local statistics for decoded quote requests.
#[derive(Clone, Debug, Default)]
pub struct QuoteMetrics {
    /// Decoded quote calls received.
    pub requests: u64,
    /// Calls rejected before matching.
    pub rejected: u64,
    /// Successful matching jobs, including no-match results.
    pub completed: u64,
    /// Failed or panicked matching jobs.
    pub failed: u64,
    /// Currently occupied matching permits.
    pub in_flight: u32,
    /// Cumulative admitted job duration in microseconds.
    pub total_duration_micros: u64,
}

#[derive(Debug)]
struct State {
    /// Most maker projections one quote accepts; see [`Config::max_live_orders`].
    max_live_orders: usize,
    /// Most makers one plan may contain; see [`Config::max_makers_per_match`].
    max_makers_per_match: usize,
    concurrency: u32,
    ready: AtomicBool,
    slots: Arc<Semaphore>,
    requests: AtomicU64,
    rejected: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    duration_micros: AtomicU64,
}

/// Cloneable service interface. Owns worker capacity, independently of HTTP.
#[derive(Clone, Debug)]
pub struct QuoteService {
    state: Arc<State>,
}

struct Job {
    state: Arc<State>,
    _permit: OwnedSemaphorePermit,
    started: Instant,
    success: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        let counter = if self.success { &self.state.completed } else { &self.state.failed };
        counter.fetch_add(1, Ordering::Relaxed);
        self.state.duration_micros.fetch_add(
            self.started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );
    }
}

impl QuoteService {
    /// Create a runtime after validating the service limits.
    pub fn new(config: &Config) -> Result<Self, Error> {
        config.validate().map_err(Error::Config)?;
        Ok(Self {
            state: Arc::new(State {
                max_live_orders: config.max_live_orders,
                max_makers_per_match: config.max_makers_per_match,
                concurrency: config.max_concurrent_quotes,
                ready: AtomicBool::new(true),
                slots: Arc::new(Semaphore::new(config.max_concurrent_quotes as usize)),
                requests: AtomicU64::new(0),
                rejected: AtomicU64::new(0),
                completed: AtomicU64::new(0),
                failed: AtomicU64::new(0),
                duration_micros: AtomicU64::new(0),
            }),
        })
    }

    /// Maximum maker projections allowed in one call, which is also the number of live
    /// orders admission keeps per condition.
    pub fn max_live_orders(&self) -> usize {
        self.state.max_live_orders
    }

    /// Maximum makers one plan may contain; the engine truncates its sweep there.
    pub fn max_makers_per_match(&self) -> usize {
        self.state.max_makers_per_match
    }

    /// Whether shutdown has not yet begun. This does not promise spare capacity.
    pub fn is_ready(&self) -> bool {
        self.state.ready.load(Ordering::Acquire)
    }

    /// Stop admission. Calls that already own a permit may finish.
    pub fn begin_shutdown(&self) {
        self.state.ready.store(false, Ordering::Release);
    }

    /// Wait for admitted jobs after admission has stopped.
    pub(crate) async fn drain(&self) {
        let _all = self.state.slots.acquire_many(self.state.concurrency).await;
    }

    /// Read approximate process-local counters.
    pub fn metrics(&self) -> QuoteMetrics {
        QuoteMetrics {
            requests: self.state.requests.load(Ordering::Relaxed),
            rejected: self.state.rejected.load(Ordering::Relaxed),
            completed: self.state.completed.load(Ordering::Relaxed),
            failed: self.state.failed.load(Ordering::Relaxed),
            in_flight: self.state.concurrency - self.state.slots.available_permits() as u32,
            total_duration_micros: self.state.duration_micros.load(Ordering::Relaxed),
        }
    }

    /// Calculate a stateless quote from untrusted projections, with at most
    /// [`Self::max_makers_per_match`] makers in the plan. This does not authenticate orders.
    pub async fn quote(
        &self,
        condition: U256,
        makers: Vec<RestingOrder>,
        taker: RestingOrder,
    ) -> Result<Option<Plan>, QuoteError> {
        self.state.requests.fetch_add(1, Ordering::Relaxed);
        let admission = || {
            if !self.is_ready() {
                return Err(QuoteError::ShuttingDown);
            }
            if makers.len() > self.state.max_live_orders {
                return Err(QuoteError::InvalidInput("Too many maker orders".into()));
            }
            let permit =
                self.state.slots.clone().try_acquire_owned().map_err(|_| QuoteError::Capacity)?;
            if !self.is_ready() {
                return Err(QuoteError::ShuttingDown);
            }
            Ok(permit)
        };
        let permit = admission().inspect_err(|_| {
            self.state.rejected.fetch_add(1, Ordering::Relaxed);
        })?;
        let job = Job {
            state: self.state.clone(),
            _permit: permit,
            started: Instant::now(),
            success: false,
        };
        let max_makers = self.state.max_makers_per_match;
        tokio::task::spawn_blocking(move || {
            // Capture the complete guard, including its permit, until the job exits.
            let mut job = job;
            let result = (|| {
                let mut engine = Engine::new(condition)?;
                for maker in makers {
                    engine.rest(maker)?;
                }
                engine.prepare_bounded(taker, max_makers)
            })();
            job.success = result.is_ok();
            result
        })
        .await?
        .map_err(QuoteError::from)
    }
}
