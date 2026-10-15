//! Signed-order admission, matching commitment, cancellation, and reads over the durable ledger.
//!
//! Admission gathers all chain evidence (block snapshot, Exchange constants, taker and selected
//! maker validation, simulation, fee estimation, and the provider nonce) before taking the
//! chain-wide settlement lock, then holds the lock only for the database re-checks, the signed
//! bytes, and the reservation commit. No `eth_*` call runs under the lock.

use std::{
    collections::{HashMap, hash_map::Entry},
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy::{
    primitives::{Address, B256, U256},
    providers::{DynProvider, Provider, ProviderBuilder},
};
use book_core::Engine;
use book_types::{ConditionId, Module, Plan, RestingOrder, SHARE, Side, SignedOrder};
use futures::{StreamExt, stream};
use tokio::sync::Semaphore;

mod admission;
use admission::{
    Accepted, Caps, Decision, Execution, Limits, MakerVerdict, Offer, Planned, Remainder, Stale,
    TakerFacts, UNPREPARED, Unfilled, admission_rejection, simulation_rejection,
};
mod settlement;
use settlement::RecoveryStats;
pub(crate) use settlement::RecoveryTask;

use crate::{
    Config, QuoteError, QuoteService,
    backstop::{Backstop, BackstopError, IssuedPermit, QuoteOutcome, QuoteRequest},
    cancel::{CancelError, CancelRequest},
    chain::{AlloyChain, Chain},
    exchange::{BlockContext, Exchange, ExchangeError, PreparedMatch, ValidatedOrder},
    metrics::{self, BackstopQuoteResult, SettlementEvent},
    operator::{Estimate, Operator},
    storage::{
        NewPermit, NewSettlement, OrderBookStorage, OrderFilter, OrderRecord, Page,
        SettlementRecord, StorageError, StoredOrder, TradeFilter,
    },
    types::rpc::{
        BackstopDepth, BackstopRequest, CancelAll, CancelMarket, CancelOrders, Capabilities,
        CapabilitiesBackstop, CapabilitiesBackstopPermits, CapabilitiesSettlements,
        GetBookResponse, GetOrdersParameters, GetTradesParameters, MAX_HASHES, MAX_LIMIT,
        MAX_TIMESTAMP_LEAD, NotCancelled, OrderStatus, OrderType, PageParameters, PriceLevel,
        PriceLevels, Rejection, SortDirection, SubmitOrderParameters,
    },
};

/// Re-plans allowed when validating the selected makers changes what can be filled.
const MAX_REPLANS: usize = 4;
/// Selected makers validated against the chain at once.
const MAKER_VALIDATION_CONCURRENCY: usize = 16;
/// Public message for a backstop slippage above the pool's policy `maxSlippageBps`.
const SLIPPAGE: &str = "backstop slippage exceeds the pool policy maximum";

/// Owner, token, and position identifier of a maker asset.
type AssetKey = (Address, Address, Option<U256>);

/// Admission, lookup, cancellation, or settlement failure.
#[derive(Debug, thiserror::Error)]
pub enum BookError {
    /// The request was refused for a reason the client can act on.
    #[error("{0:?}: {1}")]
    Rejected(Rejection, String),
    /// No accepted order has this hash in the configured Exchange.
    #[error("order not found")]
    NotFound,
    /// Too many book requests are already running.
    #[error("book request capacity reached")]
    Capacity,
    /// Shutdown has started.
    #[error("book service is shutting down")]
    ShuttingDown,
    /// The request did not complete before its deadline.
    #[error("book request deadline exceeded")]
    Timeout,
    /// The provider's chain ID differs from configuration.
    #[error("chain ID does not match the configured Exchange")]
    WrongChain,
    /// The Exchange is paused at the pinned block; nothing can be validated or matched.
    #[error("Exchange is paused")]
    Paused,
    /// Startup could not establish chain, storage, or operator access.
    #[error("startup failed: {0}")]
    Startup(String),
    /// Operator preparation, broadcast, or receipt access failed.
    #[error(transparent)]
    Operator(#[from] crate::operator::OperatorError),
    /// Storage failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Contract access failed.
    #[error(transparent)]
    Exchange(#[from] ExchangeError),
    /// Matching failed.
    #[error(transparent)]
    Quote(#[from] QuoteError),
    /// Cancellation signature verification could not be completed.
    #[error(transparent)]
    Cancel(#[from] CancelError),
    /// Provider access failed.
    #[error(transparent)]
    Transport(#[from] alloy::transports::TransportError),
    /// The LMSR backstop could not be connected or quoted. Declines are not errors; only a
    /// slippage request above the pool's policy maximum is a client error.
    #[error(transparent)]
    Backstop(#[from] BackstopError),
}

impl BookError {
    fn rejected(rejection: Rejection, message: impl Into<String>) -> Self {
        Self::Rejected(rejection, message.into())
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::rejected(Rejection::Invalid, message)
    }
    fn retry(message: impl Into<String>) -> Self {
        Self::rejected(Rejection::Unfillable, message)
    }
}

/// Owns bounded access to a persistent book. PostgreSQL owns arrival order.
#[derive(Clone, Debug)]
pub struct BookService {
    state: Arc<State>,
}

#[derive(Debug)]
struct State {
    operator: Operator,
    poll_interval: Duration,
    /// Unmined settlements admitted at once; see [`crate::SettlementConfig::max_unmined`].
    max_unmined: u32,
    /// Unmined age after which recovery fee-bumps instead of rebroadcasting unchanged.
    stuck_after: Duration,
    /// Replacement envelopes allowed per settlement.
    max_fee_bumps: u32,
    /// Ceiling for a replacement's `maxFeePerGas` in wei.
    max_fee_per_gas: u128,
    /// Consecutive missing receipts before a mined settlement is unmined again.
    max_receipt_misses: u32,
    /// Count a maker's other live orders against its balance; see [`Config::strict_funding`].
    strict_funding: bool,
    /// Every chain read and resend outside the Exchange adapter.
    chain: Arc<dyn Chain>,
    exchange: Exchange<DynProvider>,
    storage: OrderBookStorage,
    chain_id: u64,
    quotes: QuoteService,
    /// Permits for submissions and cancellations, which take the settlement lock.
    submit_slots: Semaphore,
    submit_concurrency: u32,
    /// Permits for reads, so queued submissions cannot starve lookups.
    read_slots: Semaphore,
    read_concurrency: u32,
    timeout: Duration,
    ready: AtomicBool,
    /// Process-local recovery worker statistics reported by `getCapabilities`.
    recovery: RecoveryStats,
    /// Operator clock when this process started (unix seconds). A broadcast recorded before
    /// it belongs to an earlier process and does not delay the first resend after a restart.
    started_at: u64,
    /// LMSR backstop, when configured: quotes the residual of a `fak` order that asks for it.
    backstop: Option<Arc<Backstop>>,
}

/// Chain evidence for a planned match, gathered before the settlement lock.
struct PlannedSettlement {
    prepared: PreparedMatch,
    estimate: Estimate,
    provider_nonce: u64,
}

/// Facts the settlement section needs from the pre-lock section, besides the decision.
struct Admitted<'a> {
    id: B256,
    condition: ConditionId,
    block: B256,
    module: Option<Module>,
    order_type: OrderType,
    taker: &'a ValidatedOrder,
    key: AssetKey,
    offer: Offer,
    accepted: Accepted,
    stale: &'a Stale,
    now: u64,
}

/// Outcome of an accepted submission: the stored order, the settlements committed with it,
/// and the backstop permit recorded for its residual, if one was issued.
#[derive(Debug)]
pub(crate) struct Submission {
    pub stored: StoredOrder,
    pub settlements: Vec<SettlementRecord>,
    pub backstop: Option<Box<IssuedPermit>>,
}

/// Everything a [`BookService`] is built from. [`BookService::connect`] constructs these from
/// a [`Config`]; tests and embedders may supply their own, for example a scripted
/// [`Chain`] over real storage.
pub struct Dependencies {
    /// The durable ledger. Must already be migrated and configured with the pipeline bound.
    pub storage: OrderBookStorage,
    /// Exchange reads for admission, bound to the same chain as `chain`.
    pub exchange: Exchange<DynProvider>,
    /// Chain reads and resends for admission, cancellation, and recovery.
    pub chain: Arc<dyn Chain>,
    /// Local signer for settlements. Its authorization must already be verified.
    pub operator: Operator,
    /// LMSR backstop, when configured.
    pub backstop: Option<Arc<Backstop>>,
    /// Matching workers.
    pub quotes: QuoteService,
}

impl std::fmt::Debug for Dependencies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dependencies")
            .field("chain", &self.chain)
            .field("operator", &self.operator)
            .field("backstop", &self.backstop.as_ref().map(|backstop| backstop.policy()))
            .finish_non_exhaustive()
    }
}

impl BookService {
    /// Assemble a service over already-connected dependencies. No I/O: `config` must have
    /// passed validation and the dependencies must have passed their own startup checks.
    pub fn new(config: &Config, dependencies: Dependencies) -> Self {
        let admission = &config.admission;
        let Dependencies { storage, exchange, chain, operator, backstop, quotes } = dependencies;
        Self {
            state: Arc::new(State {
                operator,
                poll_interval: admission.settlement.poll_interval,
                max_unmined: admission.settlement.max_unmined,
                stuck_after: admission.settlement.stuck_after,
                max_fee_bumps: admission.settlement.max_fee_bumps,
                max_fee_per_gas: admission.settlement.max_fee_per_gas,
                max_receipt_misses: admission.settlement.max_receipt_misses,
                strict_funding: config.strict_funding,
                chain,
                exchange,
                storage,
                chain_id: admission.chain_id,
                quotes,
                submit_slots: Semaphore::new(permits(admission.max_concurrent_requests)),
                submit_concurrency: admission.max_concurrent_requests,
                read_slots: Semaphore::new(permits(config.max_concurrent_reads)),
                read_concurrency: config.max_concurrent_reads,
                timeout: admission.request_timeout,
                ready: AtomicBool::new(true),
                recovery: RecoveryStats::default(),
                started_at: Self::now(),
                backstop,
            }),
        }
    }

    /// Connect storage and the configured chain, and verify the operator, before serving.
    /// The chain ID is verified once here; requests pin a block hash instead.
    #[tracing::instrument(
        skip_all,
        fields(chain_id = config.admission.chain_id, exchange = %config.admission.exchange)
    )]
    pub async fn connect(config: &Config, quotes: QuoteService) -> Result<Self, BookError> {
        let admission = &config.admission;
        let provider = ProviderBuilder::new().connect_http(admission.rpc_url.clone()).erased();
        let startup = async {
            if provider.get_chain_id().await? != admission.chain_id {
                return Err(BookError::WrongChain);
            }
            if provider.get_code_at(admission.exchange).await?.is_empty() {
                return Err(BookError::Startup("Exchange has no deployed code".into()));
            }
            let storage = OrderBookStorage::connect(
                &admission.database_url,
                admission.chain_id,
                admission.exchange,
                config.pool_size(),
            )
            .await?
            .with_max_unmined(admission.settlement.max_unmined);
            let key = std::fs::read_to_string(&admission.settlement.operator_key_file)
                .map_err(|_| BookError::Startup("cannot read operator key file".into()))?;
            let signer = key
                .trim()
                .parse()
                .map_err(|_| BookError::Startup("invalid operator key file".into()))?;
            let operator = Operator::new(signer, admission.chain_id, admission.exchange);
            let chain = AlloyChain::new(
                provider.clone(),
                operator.address(),
                admission.exchange,
                admission.chain_id,
            );
            chain.preflight().await?;
            let chain: Arc<dyn Chain> = Arc::new(chain);
            let backstop = match &config.backstop {
                None => None,
                Some(backstop) => {
                    let backstop = Backstop::connect(
                        chain.clone(),
                        admission.chain_id,
                        backstop,
                        operator.address(),
                    )
                    .await
                    .map_err(|error| BookError::Startup(format!("backstop: {error}")))?;
                    tracing::info!(
                        signer = %backstop.signer(),
                        policy = %backstop.policy(),
                        pools = backstop.pools(),
                        "Backstop connected"
                    );
                    Some(Arc::new(backstop))
                }
            };
            Ok(Self::new(
                config,
                Dependencies {
                    storage,
                    exchange: Exchange::new(admission.exchange, provider),
                    chain,
                    operator,
                    backstop,
                    quotes,
                },
            ))
        };
        tokio::time::timeout(admission.request_timeout, startup)
            .await
            .map_err(|_| BookError::Timeout)?
    }

    /// Operator clock in unix seconds.
    pub(crate) fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
    }

    pub(crate) fn begin_shutdown(&self) {
        self.state.ready.store(false, Ordering::Release);
    }
    pub(crate) async fn drain(&self) {
        let _submits = self.state.submit_slots.acquire_many(self.state.submit_concurrency).await;
        let _reads = self.state.read_slots.acquire_many(self.state.read_concurrency).await;
    }

    /// Run `work` under a permit and the request deadline, refusing it once shutdown began.
    async fn bounded<T>(
        &self,
        slots: &Semaphore,
        work: impl Future<Output = Result<T, BookError>>,
    ) -> Result<T, BookError> {
        if !self.state.ready.load(Ordering::Acquire) {
            return Err(BookError::ShuttingDown);
        }
        self.limited(slots, async {
            if !self.state.ready.load(Ordering::Acquire) {
                return Err(BookError::ShuttingDown);
            }
            work.await
        })
        .await
    }

    /// Run `work` under a permit and the request deadline without the readiness check, so
    /// `getCapabilities` can still answer (and report `ready: false`) while requests drain.
    async fn limited<T>(
        &self,
        slots: &Semaphore,
        work: impl Future<Output = Result<T, BookError>>,
    ) -> Result<T, BookError> {
        let _permit = slots.try_acquire().map_err(|_| BookError::Capacity)?;
        tokio::time::timeout(self.state.timeout, work).await.map_err(|_| BookError::Timeout)?
    }

    /// Hash of the latest block, pinning every chain read of one request.
    async fn snapshot(&self) -> Result<B256, BookError> {
        Ok(self.state.chain.latest_block_hash().await?)
    }

    /// Local shape checks, with no chain call: the condition must be one a market module can
    /// have produced, then the engine's own order checks. The chain does not enforce the
    /// binary and negative-risk shapes on the trading path and would settle positions on a
    /// malformed identifier that no resolver can ever report, so they are refused here.
    fn check_shape(&self, order: &SignedOrder) -> Result<ConditionId, BookError> {
        let condition = ConditionId::from_position(order.token_id);
        let Some(module) = condition.module() else {
            return Err(BookError::invalid("unknown market module"));
        };
        if condition.reserved() != 0 {
            return Err(BookError::invalid("condition reserved bits must be zero"));
        }
        match module {
            Module::Binary if condition.arity() != 0 || condition.index() != 0 => {
                return Err(BookError::invalid("binary condition must have zero arity and index"));
            }
            Module::NegRisk if condition.arity() < 2 => {
                return Err(BookError::invalid(
                    "negative-risk event needs at least two conditions",
                ));
            }
            Module::NegRisk if condition.index() > condition.arity() => {
                return Err(BookError::invalid(
                    "negative-risk condition index exceeds the event arity",
                ));
            }
            // Combinatorial shape is settled by the on-chain preparation read in `admit`.
            Module::Binary | Module::NegRisk | Module::Combinatorial => {}
        }
        let projection = order.projection(self.state.chain_id, *self.state.exchange.address());
        Engine::new(condition.as_engine_id())
            .and_then(|mut engine| {
                engine.rest(RestingOrder { order: projection, remaining: order.maker_amount })
            })
            .map_err(|error| BookError::invalid(error.to_string()))?;
        Ok(condition)
    }

    /// Admit an order and commit any crossing match as one durable transaction.
    ///
    /// Before the chain lock: policy and shape checks, a pool-level duplicate and tombstone
    /// read, one block snapshot, the block-constant Exchange state, taker validation, the
    /// stored book, the maker's commitment in the asset it gives, a plan over the stored
    /// projections, validation of only the makers the plan selects (re-planning when the
    /// chain disagrees with the store), simulation, fee estimation, and the provider nonce.
    /// Under the lock: the duplicate, tombstone, reservation, and funding re-checks, the
    /// pipeline gate (at most `max_unmined` settlements without a receipt), the order insert,
    /// maker closes, local signing with the next consecutive nonce, and the reservation
    /// commit, which re-verifies every quantity. Returned settlements are `matched`: signed,
    /// reserved, and committed before broadcast. Makers the chain reported gone are closed
    /// whether or not the taker is accepted.
    ///
    /// A `fak` order that asks for the backstop has what funds the shares the book left it
    /// missing, at its limit, offered to the LMSR pool of its condition between the plan and
    /// the settlement preparation, and the signed permit is recorded under the lock in the
    /// same transaction as the order; see [`Self::quote_backstop`].
    #[tracing::instrument(skip_all, fields(order = tracing::field::Empty))]
    pub(crate) async fn submit(
        &self,
        parameters: SubmitOrderParameters,
    ) -> Result<Submission, BookError> {
        let _timer = metrics::Timer::start(metrics::SUBMIT_SECONDS);
        let result = self.admit(parameters).await;
        match &result {
            Ok(Submission { stored, settlements, backstop }) => {
                let status = stored.status_at(Self::now());
                metrics::order_accepted(status);
                tracing::info!(
                    ?status,
                    trades = settlements.len(),
                    backstop = backstop.is_some(),
                    "Order accepted"
                );
            }
            Err(BookError::Rejected(rejection, reason)) => {
                metrics::rejected(*rejection);
                tracing::debug!(?rejection, reason, "Order rejected");
            }
            Err(error) => tracing::debug!(%error, "Order submission failed"),
        }
        result
    }

    /// [`Self::submit`] without its span and metrics; see there for the admission sequence.
    ///
    /// The decisions live in [`admission`]; this method only gathers facts and applies them.
    /// The policy and identity checks use the entry clock; the admission clock is read once
    /// after the chain facts are pinned, so expiry, tombstone, and commitment reads and
    /// `received_at` share one instant that is not older than the block the order was
    /// validated at.
    async fn admit(&self, parameters: SubmitOrderParameters) -> Result<Submission, BookError> {
        let entry = Self::now();
        let execution = Execution::parse(&parameters, entry)?;
        let order = parameters.order;
        let id = order.signing_hash(self.state.chain_id, *self.state.exchange.address());
        tracing::Span::current().record("order", tracing::field::display(id));
        let condition = self.check_shape(&order)?;
        self.check_backstop_request(execution, condition)?;
        self.bounded(&self.state.submit_slots, async {
            let state = &*self.state;
            let limits = self.limits();
            // ---- facts at a pinned block (I/O) ----
            let existing = state.storage.get(id).await?;
            let tombstoned = match &existing {
                None => state.storage.tombstoned(id, order.maker).await?,
                Some(_) => false,
            };
            // Status and tombstone are reported before validation: a known hash with other
            // signature bytes is still that order. The offer repeats this at the pinned clock.
            admission::check_identity(existing.as_ref(), tombstoned, entry)?;
            let block = self.snapshot().await?;
            let context =
                state.exchange.block_context(state.chain_id, block, order.token_id).await?;
            // A pause fails every validation; it must not be mistaken for unfunded makers.
            if context.paused() {
                return Err(BookError::Paused);
            }
            // An unprepared combinatorial condition cannot be traded at all; checked before
            // validation so it is not reported as unfunded (a sell has no positions) or rested.
            let module = condition.module();
            let prepared = state
                .exchange
                .condition_prepared(&context, condition)
                .await
                .map_err(|error| admission_rejection(error, module))?;
            if !prepared {
                return Err(BookError::rejected(Rejection::Unprepared, UNPREPARED));
            }
            let taker = state
                .exchange
                .validate(order, &context)
                .await
                .map_err(|error| admission_rejection(error, module))?;
            let now = Self::now();
            let live =
                state.storage.live_orders(condition, now, limits.max_live_orders + 1).await?;
            // What the maker already promised in the asset it gives, read without the lock.
            // The lock section re-reads it; this rejects the common case early.
            let key = context.asset_key(&taker.signed);
            let committed = state
                .storage
                .committed_asset(key.0, key.1, key.2, now, limits.strict_funding)
                .await?;
            // ---- decide (pure) ----
            let facts = TakerFacts { existing: existing.as_ref(), tombstoned, committed };
            let offer = admission::offer(&taker, &facts, live.len(), &limits, now)?;
            let planned = self
                .plan_match(
                    &context,
                    condition,
                    &taker,
                    admission::projection(&taker, offer),
                    &live,
                )
                .await;
            let Decision { verdict, stale } =
                admission::decide(execution, offer, &taker.resting.order, planned);
            let result = match verdict {
                Ok(accepted) => {
                    tracing::debug!(
                        missing = %accepted.unfilled.missing,
                        kept = %accepted.unfilled.kept,
                        slack = %accepted.unfilled.slack,
                        limit = %accepted.unfilled.limit,
                        makers = accepted.plan.as_ref().map_or(0, |plan| plan.makers.len()),
                        "Book match resolved"
                    );
                    self.settle(Admitted {
                        id,
                        condition,
                        block,
                        module,
                        order_type: execution.order_type(),
                        taker: &taker,
                        key,
                        offer,
                        accepted,
                        stale: &stale,
                        now,
                    })
                    .await
                }
                Err(error) => Err(error),
            };
            // The chain already said these makers are gone; record that even when this
            // taker is refused (policy, simulation, lock re-check, or commit), so the
            // stored book stays honest. On success they were closed under the lock.
            if result.is_err() {
                self.close_stale(&stale).await;
            }
            result
        })
        .await
    }

    /// Service limits the admission decisions apply.
    fn limits(&self) -> Limits {
        Limits {
            max_live_orders: self.state.quotes.max_live_orders(),
            max_unmined: self.state.max_unmined,
            strict_funding: self.state.strict_funding,
        }
    }

    /// Refuse a `fak` backstop request whose slippage exceeds the registered pool's policy
    /// maximum before any chain or storage work, so a malformed request is never admitted
    /// book-only. Without a backstop or a pool for the condition the slippage cannot be
    /// checked and the order proceeds book-only (declined `no_pool` at quote time).
    fn check_backstop_request(
        &self,
        execution: Execution,
        condition: ConditionId,
    ) -> Result<(), BookError> {
        let Execution::Fak { backstop: Some(request) } = execution else {
            return Ok(());
        };
        let pool = self.state.backstop.as_ref().and_then(|backstop| backstop.pool(condition));
        if pool.is_some_and(|pool| request.slippage_bps > pool.max_slippage_bps) {
            return Err(BookError::invalid(SLIPPAGE));
        }
        Ok(())
    }

    /// Offer what funds a `fak` order's missing shares at its limit ([`Unfilled::kept`]) to
    /// the backstop pool of its condition and return the signed permit, or `None` for a
    /// book-only outcome. Never the slack: the pool is asked for the shares the book left,
    /// not for the collateral a below-limit fill left over.
    ///
    /// Runs after [`admission::decide`] accepted the order with a
    /// [`Remainder::Kill`] carrying the request, and before the settlement is prepared, at
    /// the admission block, without the chain lock. The trader's outstanding permit on the
    /// pool is read from the storage pool here (the lock section re-checks it) and declines
    /// with `declined_outstanding`. Every pool refusal is recorded by its
    /// [`metrics::BackstopQuoteResult`] label and yields a book-only fill. A slippage above
    /// the policy maximum is a client error; any other backstop failure (provider, signing)
    /// is logged, recorded as `declined_revert`, and also yields a book-only fill: the taker
    /// asked for a best-effort leg, and a pool outage must not refuse the book leg that is
    /// already decided.
    async fn quote_backstop(
        &self,
        request: BackstopRequest,
        taker: &ValidatedOrder,
        condition: ConditionId,
        block: B256,
        unfilled: &Unfilled,
    ) -> Result<Option<Box<IssuedPermit>>, BookError> {
        let Some(backstop) = &self.state.backstop else {
            tracing::debug!("Backstop requested but not configured; book-only");
            metrics::backstop_quote(BackstopQuoteResult::DeclinedNoPool);
            return Ok(None);
        };
        let Some(pool) = backstop.pool(condition) else {
            tracing::debug!("No backstop pool for the condition; book-only");
            metrics::backstop_quote(BackstopQuoteResult::DeclinedNoPool);
            return Ok(None);
        };
        let trader = taker.signed.maker;
        if let Some(outstanding) = self.state.storage.outstanding_permit(pool.pool, trader).await? {
            tracing::debug!(nonce = %outstanding.nonce, "Trader holds an outstanding backstop permit; book-only");
            metrics::backstop_quote(BackstopQuoteResult::DeclinedOutstanding);
            return Ok(None);
        }
        let quote = QuoteRequest {
            block,
            condition,
            trader,
            outcome: taker.signed.token_id.to_be_bytes::<32>()[31],
            residual: unfilled.kept,
            limit: unfilled.limit,
            slippage_bps: request.slippage_bps,
        };
        match backstop.quote(&quote).await {
            Ok(QuoteOutcome::Accepted(permit)) => {
                tracing::debug!(
                    pool = %permit.pool,
                    amount = %permit.amount,
                    quoted = %permit.quoted_output,
                    minimum = %permit.minimum_output,
                    nonce = %permit.nonce,
                    deadline = permit.deadline,
                    "Backstop quote accepted"
                );
                Ok(Some(permit))
            }
            Ok(QuoteOutcome::Declined(reason)) => {
                tracing::debug!(?reason, "Backstop declined the residual; book-only");
                metrics::backstop_quote(reason.metric());
                Ok(None)
            }
            Err(BackstopError::Slippage { .. }) => Err(BookError::invalid(SLIPPAGE)),
            Err(error) => {
                tracing::warn!(%error, "Backstop quote failed; order continues book-only");
                metrics::backstop_quote(BackstopQuoteResult::DeclinedRevert);
                Ok(None)
            }
        }
    }

    /// Quote the backstop for a killed remainder that asked for it, prepare, simulate, and
    /// estimate the planned settlement without the lock, then take the chain lock for the
    /// re-checks, the order insert, maker closes, local signing with the next consecutive
    /// nonce, the reservation commit, the backstop permit insert, and the broadcast.
    ///
    /// The pool is consulted only once the book leg is decided, at the same pinned block,
    /// and before any chain lock is taken; see [`Self::quote_backstop`]. The permit is
    /// recorded in the same transaction as the order after the trader's outstanding permit
    /// on the pool is re-read under the lock; a permit found there, or a nonce already
    /// recorded, drops this permit (`declined_outstanding`) while the book leg still
    /// commits. The `fak` remainder is cancelled as without a backstop: the pool leg is
    /// off-book and never changes `remaining`.
    async fn settle(&self, admitted: Admitted<'_>) -> Result<Submission, BookError> {
        let Admitted {
            id,
            condition,
            block,
            module,
            order_type,
            taker,
            key,
            offer,
            accepted,
            stale,
            now,
        } = admitted;
        let Accepted { plan, makers, remainder, unfilled } = accepted;
        let state = &*self.state;
        let operator = &state.operator;
        let limits = self.limits();
        let permit = match remainder {
            Remainder::Kill { backstop: Some(request) } if !unfilled.missing.is_zero() => {
                self.quote_backstop(request, taker, condition, block, &unfilled).await?
            }
            Remainder::Kill { backstop: Some(_) } => {
                tracing::debug!("Book filled every share; backstop not consulted");
                None
            }
            Remainder::Kill { backstop: None } | Remainder::Rest { .. } => None,
        };
        let settlement = match plan {
            None => None,
            Some(plan) => {
                let prepared =
                    state.exchange.prepare(plan, taker, &makers, operator.address(), block)?;
                let (simulated, estimate, provider_nonce) = futures::join!(
                    state.exchange.simulate(&prepared),
                    state.chain.estimate(&prepared),
                    state.chain.pending_nonce(operator.address()),
                );
                simulated.map_err(|error| simulation_rejection(error, module))?;
                Some(PlannedSettlement {
                    prepared,
                    estimate: estimate?,
                    provider_nonce: provider_nonce?,
                })
            }
        };

        // Everything below holds the chain lock and performs no chain calls.
        let mut guard = state.storage.begin(operator.address()).await?;
        let lock_timer = metrics::Timer::start(metrics::SUBMIT_LOCK_SECONDS);
        let existing = guard.get_order(id).await?;
        let tombstoned = match &existing {
            None => guard.tombstoned(id, taker.signed.maker).await?,
            Some(_) => false,
        };
        let committed =
            guard.committed_asset(key.0, key.1, key.2, now, limits.strict_funding).await?;
        let unmined = match settlement {
            Some(_) => Some(guard.unmined_count().await?),
            None => None,
        };
        let locked = TakerFacts { existing: existing.as_ref(), tombstoned, committed };
        admission::recheck(taker, offer, &locked, unmined, &limits, now).inspect_err(|error| {
            tracing::debug!(%error, %committed, ?unmined, "Admission re-check failed under the lock");
        })?;
        let record = OrderRecord {
            id,
            condition,
            order: taker.signed.clone(),
            validation_block: block,
            remaining_at_validation: taker.resting.remaining,
            order_type,
            received_at: now,
            expiration: match remainder {
                Remainder::Rest { expiration } => expiration,
                Remainder::Kill { .. } => None,
            },
        };
        // Inserted live; a full commitment (fills and slack reaching the signed total)
        // flips it to matched in `persist_settlement`, and an immediate order still live
        // after that is cancelled before commit, so it never rests. The order of the two
        // matters: a whole `fok` or `fak` is `matched`, not `cancelled`.
        guard.insert_order(record, OrderStatus::Live, limits.max_live_orders + 1).await?;
        guard.close_orders(&stale.matched, OrderStatus::Matched).await?;
        guard.close_orders(&stale.invalid, OrderStatus::Invalid).await?;
        let mut settlements = Vec::new();
        if let Some(PlannedSettlement { prepared, estimate, provider_nonce }) = settlement {
            let plan = prepared.plan().clone();
            let (orders, assets) = admission::reservations(&plan, taker, &makers, unfilled.slack)?;
            // Every stored nonce is consumed or will be; a lagging provider may report a
            // pending count below a finalized settlement's nonce.
            let stored_nonce = guard.max_nonce().await?.map_or(0, |n| n.saturating_add(1));
            let nonce = provider_nonce.max(stored_nonce);
            let signed = operator.sign(&prepared, &estimate, nonce).await?;
            let settlement = guard
                .persist_settlement(NewSettlement {
                    plan,
                    transaction_hash: signed.hash,
                    raw_transaction: signed.raw_transaction,
                    nonce: signed.nonce,
                    committed_at: now,
                    orders,
                    assets,
                })
                .await
                .map_err(|error| match error {
                    // A reservation moved between the unlocked reads and the commit.
                    StorageError::SettlementConflict(reason) => {
                        tracing::debug!(%reason, %id, "Settlement conflict; client may retry");
                        BookError::retry("liquidity changed; retry")
                    }
                    other => other.into(),
                })?;
            settlements.push(settlement);
        }
        let mut backstop = None;
        let mut backstop_result = None;
        if let Some(issued) = permit {
            let outstanding = guard.outstanding_permit(issued.pool, issued.trader).await?;
            let recorded = match outstanding {
                Some(_) => Err(StorageError::PermitConflict),
                None => guard.insert_permit(&new_permit(&issued, id), now).await,
            };
            match recorded {
                Ok(()) => {
                    backstop_result = Some(BackstopQuoteResult::Accepted);
                    backstop = Some(issued);
                }
                Err(StorageError::PermitConflict) => {
                    tracing::debug!(
                        pool = %issued.pool,
                        nonce = %issued.nonce,
                        "Backstop permit raced an outstanding one; dropped, book leg kept"
                    );
                    backstop_result = Some(BackstopQuoteResult::DeclinedOutstanding);
                }
                Err(error) => return Err(error.into()),
            }
        }
        match remainder {
            Remainder::Rest { .. } => {}
            Remainder::Kill { .. } => guard.close_orders(&[id], OrderStatus::Cancelled).await?,
        }
        let stored = guard.get_order(id).await?.ok_or(BookError::NotFound)?;
        // This commit is the only boundary after which broadcasting is permitted.
        guard.commit().await?;
        drop(lock_timer);
        if let Some(result) = backstop_result {
            metrics::backstop_quote(result);
        }
        if let Some(permit) = &backstop {
            tracing::info!(
                pool = %permit.pool,
                trader = %permit.trader,
                nonce = %permit.nonce,
                amount = %permit.amount,
                deadline = permit.deadline,
                "Backstop permit issued"
            );
        }
        for settlement in &settlements {
            metrics::settlement(SettlementEvent::Committed);
            tracing::info!(
                settlement = %settlement.transaction_hash,
                nonce = settlement.nonce,
                makers = settlement.plan.makers.len(),
                "Settlement committed"
            );
            // Best effort for fast inclusion; the recovery worker owns retries.
            if let Err(error) = self.broadcast(settlement).await {
                let hash = settlement.transaction_hash;
                tracing::debug!(%error, %hash, "Initial broadcast deferred to recovery");
            }
        }
        Ok(Submission { stored, settlements, backstop })
    }

    /// Close stored orders the chain reported as filled or rejected, in a short transaction
    /// of their own. Used when the taker itself is refused and when recovery blames the
    /// parties of a reverted settlement; a failure here is logged and does not replace the
    /// caller's own outcome, since the next taker repeats the closes. Returns whether the
    /// closes committed.
    async fn close_stale(&self, stale: &Stale) -> bool {
        if stale.is_empty() {
            return true;
        }
        let closed = async {
            let mut guard = self.state.storage.begin(self.state.operator.address()).await?;
            guard.close_orders(&stale.matched, OrderStatus::Matched).await?;
            guard.close_orders(&stale.invalid, OrderStatus::Invalid).await?;
            guard.commit().await
        };
        match closed.await {
            Ok(()) => {
                tracing::debug!(
                    matched = stale.matched.len(),
                    invalid = stale.invalid.len(),
                    "Closed orders the chain no longer accepts"
                );
                true
            }
            Err(error) => {
                tracing::warn!(%error, "Could not close stale orders");
                false
            }
        }
    }

    /// Plan against the stored book, then validate only the makers the plan selects.
    ///
    /// Projections come from the store ([`StoredOrder::remaining`]: the chain remaining at
    /// validation net of fills, reservations, and the slack given up) with no chain calls;
    /// same-maker orders are skipped. Each selected maker is validated at the
    /// pinned block, concurrently, and classified by [`admission::classify_maker`]; the
    /// chain-truth caps come from [`admission::cap_makers`]. Any change re-plans, at most
    /// [`MAX_REPLANS`] times. Validated makers keep the chain's remaining so durable
    /// reservations are checked against the same evidence the engine never sees. Makers
    /// found matched or invalid are reported even when planning fails.
    async fn plan_match(
        &self,
        context: &BlockContext,
        condition: ConditionId,
        taker: &ValidatedOrder,
        projection: RestingOrder,
        live: &[StoredOrder],
    ) -> Planned {
        let by_id: HashMap<B256, &StoredOrder> =
            live.iter().map(|stored| (stored.record.id, stored)).collect();
        let mut projections: Vec<RestingOrder> = live
            .iter()
            .filter(|stored| stored.record.order.maker != taker.signed.maker)
            .filter_map(|stored| {
                let remaining = stored.remaining();
                (!remaining.is_zero()).then(|| RestingOrder {
                    order: admission::stored_projection(&stored.record),
                    remaining,
                })
            })
            .collect();
        let mut validated: HashMap<B256, ValidatedOrder> = HashMap::new();
        let mut stale = Stale::default();
        let outcome = self
            .replan(
                context,
                condition,
                projection,
                &by_id,
                &mut projections,
                &mut validated,
                &mut stale,
            )
            .await;
        Planned { outcome, makers: validated.into_values().collect(), stale }
    }

    /// The replan loop of [`Self::plan_match`]: quote, validate the fresh makers, cap, and
    /// repeat until the plan converges or [`MAX_REPLANS`] is reached.
    #[expect(clippy::too_many_arguments, reason = "loop state is borrowed by the caller")]
    async fn replan(
        &self,
        context: &BlockContext,
        condition: ConditionId,
        projection: RestingOrder,
        by_id: &HashMap<B256, &StoredOrder>,
        projections: &mut Vec<RestingOrder>,
        validated: &mut HashMap<B256, ValidatedOrder>,
        stale: &mut Stale,
    ) -> Result<Option<Plan>, BookError> {
        let state = &*self.state;
        let module = condition.module();
        // Chain-wide reserved quantity per owner asset, read once per asset from the pool.
        let mut reserved: HashMap<AssetKey, U256> = HashMap::new();
        for iteration in 0..MAX_REPLANS {
            let Some(plan) = state
                .quotes
                .quote(condition.as_engine_id(), projections.clone(), projection.clone())
                .await?
            else {
                tracing::debug!(iteration, "No crossing liquidity");
                return Ok(None);
            };
            let fresh: Vec<_> = plan
                .makers
                .iter()
                .filter(|fill| !validated.contains_key(&fill.order_id))
                .filter_map(|fill| by_id.get(&fill.order_id))
                .map(|stored| {
                    let (id, order) = (stored.record.id, stored.record.order.clone());
                    async move { (id, state.exchange.validate(order, context).await) }
                })
                .collect();
            let results: Vec<(B256, Result<ValidatedOrder, ExchangeError>)> =
                stream::iter(fresh).buffer_unordered(MAKER_VALIDATION_CONCURRENCY).collect().await;
            for (id, result) in results {
                match admission::classify_maker(result, module)? {
                    MakerVerdict::Valid(valid) => {
                        validated.insert(id, *valid);
                    }
                    MakerVerdict::Matched => stale.matched.push(id),
                    MakerVerdict::Invalid => stale.invalid.push(id),
                }
            }
            for valid in plan.makers.iter().filter_map(|fill| validated.get(&fill.order_id)) {
                if let Entry::Vacant(entry) = reserved.entry(admission::asset_key(valid)) {
                    let (owner, token, token_id) = *entry.key();
                    entry.insert(state.storage.reserved_asset(owner, token, token_id).await?);
                }
            }
            let caps: Caps = admission::cap_makers(&plan, validated, by_id, &reserved)?;
            if !caps.changed {
                tracing::debug!(iteration, makers = plan.makers.len(), "Plan converged");
                return Ok(Some(plan));
            }
            tracing::debug!(
                iteration,
                makers = plan.makers.len(),
                matched = stale.matched.len(),
                invalid = stale.invalid.len(),
                capped = caps.caps.len(),
                "Chain disagreed with the stored book; re-planning"
            );
            admission::apply_caps(projections, &caps);
        }
        Err(BookError::retry("liquidity changed; retry"))
    }

    /// Read one accepted order or report it as unknown.
    #[tracing::instrument(skip_all, fields(order = %hash))]
    pub(crate) async fn get_order(&self, hash: B256) -> Result<StoredOrder, BookError> {
        self.bounded(&self.state.read_slots, async {
            self.state.storage.get(hash).await?.ok_or(BookError::NotFound)
        })
        .await
    }

    /// List accepted orders by condition, maker, and status with an exclusive sequence cursor.
    #[tracing::instrument(
        skip_all,
        fields(
            condition = ?parameters.condition_id.map(|condition| condition.0),
            maker = ?parameters.maker,
            status = ?parameters.status,
        )
    )]
    pub(crate) async fn list_orders(
        &self,
        parameters: GetOrdersParameters,
    ) -> Result<Vec<StoredOrder>, BookError> {
        let page = page(&parameters.page)?;
        let filter = OrderFilter {
            condition: parameters.condition_id,
            maker: parameters.maker,
            status: parameters.status,
        };
        self.bounded(&self.state.read_slots, async {
            Ok(self.state.storage.list_orders(&filter, &page, Self::now()).await?)
        })
        .await
    }

    /// List settlements by party, condition, and order with an exclusive sequence cursor.
    #[tracing::instrument(
        skip_all,
        fields(
            condition = ?parameters.condition_id.map(|condition| condition.0),
            account = ?parameters.account,
            order = ?parameters.hash,
        )
    )]
    pub(crate) async fn list_trades(
        &self,
        parameters: GetTradesParameters,
    ) -> Result<Vec<SettlementRecord>, BookError> {
        let page = page(&parameters.page)?;
        let filter = TradeFilter {
            account: parameters.account,
            condition: parameters.condition_id,
            hash: parameters.hash,
        };
        self.bounded(&self.state.read_slots, async {
            Ok(self.state.storage.list_settlements(&filter, &page).await?)
        })
        .await
    }

    /// Aggregate live resting orders into price levels per outcome. An order whose price or
    /// size arithmetic overflows is skipped rather than failing the whole book. When a
    /// backstop pool is registered for the condition, its one-share marginals and reserves
    /// at the latest block are reported alongside; a pool read failure leaves them out.
    #[tracing::instrument(skip_all, fields(condition = %condition.0))]
    pub(crate) async fn depth(&self, condition: ConditionId) -> Result<GetBookResponse, BookError> {
        self.bounded(&self.state.read_slots, async {
            let now = Self::now();
            let orders = self
                .state
                .storage
                .live_orders(condition, now, self.state.quotes.max_live_orders() + 1)
                .await?;
            let sequence = self.state.storage.last_sequence().await?;
            let backstop = self.backstop_depth(condition).await;
            let mut yes = Levels::default();
            let mut no = Levels::default();
            for stored in &orders {
                let order = &stored.record.order;
                let remaining = stored.remaining();
                if remaining.is_zero()
                    || order.maker_amount.is_zero()
                    || order.taker_amount.is_zero()
                {
                    continue;
                }
                let share = U256::from(SHARE);
                let outcome = order.token_id.to_be_bytes::<32>()[31];
                let levels = match outcome {
                    0 => &mut yes,
                    1 => &mut no,
                    _ => continue,
                };
                let level = match order.side {
                    // Collateral per share and shares still purchasable.
                    Side::Buy => order
                        .maker_amount
                        .checked_mul(share)
                        .and_then(|scaled| scaled.checked_div(order.taker_amount))
                        .zip(
                            remaining
                                .checked_mul(order.taker_amount)
                                .and_then(|scaled| scaled.checked_div(order.maker_amount)),
                        )
                        .and_then(|(price, size)| levels.bids.add(price, size)),
                    // Positions resting at a collateral price per share.
                    Side::Sell => order
                        .taker_amount
                        .checked_mul(share)
                        .and_then(|scaled| scaled.checked_div(order.maker_amount))
                        .and_then(|price| levels.asks.add(price, remaining)),
                };
                if level.is_none() {
                    tracing::debug!(hash = %stored.record.id, "Order skipped in depth: overflow");
                }
            }
            Ok(GetBookResponse {
                condition_id: condition,
                no: no.into(),
                sequence,
                timestamp: now,
                yes: yes.into(),
                backstop,
            })
        })
        .await
    }

    /// Backstop pool state for `orderbook_getBook`, pinned to the latest block. `None` when
    /// the backstop is disabled or has no pool for the condition, or when the chain read
    /// failed (logged; the book itself still answers).
    async fn backstop_depth(&self, condition: ConditionId) -> Option<BackstopDepth> {
        let backstop = self.state.backstop.as_ref()?;
        backstop.pool(condition)?;
        let depth = async {
            backstop.depth(self.snapshot().await?, condition).await.map_err(BookError::from)
        };
        match depth.await {
            Ok(depth) => depth,
            Err(error) => {
                tracing::warn!(%error, "Backstop depth unavailable; book reported without it");
                None
            }
        }
    }

    /// Cancel named orders after verifying the maker's signature.
    #[tracing::instrument(skip_all, fields(maker = %cancel.maker, orders = cancel.hashes.len()))]
    pub(crate) async fn cancel_orders(
        &self,
        cancel: CancelOrders,
    ) -> Result<(Vec<StoredOrder>, Vec<NotCancelled>), BookError> {
        if cancel.hashes.is_empty() || cancel.hashes.len() > MAX_HASHES {
            return Err(BookError::invalid(format!("hashes must name 1 to {MAX_HASHES} orders")));
        }
        let mut seen = std::collections::HashSet::new();
        if !cancel.hashes.iter().all(|hash| seen.insert(*hash)) {
            return Err(BookError::invalid("hashes must be distinct"));
        }
        self.bounded(&self.state.submit_slots, async {
            self.verify_cancel(&CancelRequest::Orders(&cancel)).await?;
            // Hashes this book never accepted are tombstoned for this maker at the request
            // clock; a later submission of them is refused as cancelled.
            let (cancelled, unchanged) = self
                .state
                .storage
                .cancel_orders_at(cancel.maker, &cancel.hashes, Self::now())
                .await?;
            let unchanged =
                unchanged.into_iter().map(|(hash, reason)| NotCancelled { hash, reason }).collect();
            Ok((cancelled, unchanged))
        })
        .await
    }

    /// Cancel the maker's live orders in one condition accepted at or before the cutoff.
    #[tracing::instrument(
        skip_all,
        fields(maker = %cancel.cancel.maker, condition = %cancel.condition_id.0)
    )]
    pub(crate) async fn cancel_market(
        &self,
        cancel: CancelMarket,
    ) -> Result<Vec<StoredOrder>, BookError> {
        self.check_cutoff(cancel.cancel.timestamp)?;
        self.bounded(&self.state.submit_slots, async {
            self.verify_cancel(&CancelRequest::Market(&cancel)).await?;
            Ok(self
                .state
                .storage
                .cancel_all(cancel.cancel.maker, Some(cancel.condition_id), cancel.cancel.timestamp)
                .await?)
        })
        .await
    }

    /// Cancel every live order of the maker accepted at or before the cutoff.
    #[tracing::instrument(skip_all, fields(maker = %cancel.maker))]
    pub(crate) async fn cancel_all(
        &self,
        cancel: CancelAll,
    ) -> Result<Vec<StoredOrder>, BookError> {
        self.check_cutoff(cancel.timestamp)?;
        self.bounded(&self.state.submit_slots, async {
            self.verify_cancel(&CancelRequest::All(&cancel)).await?;
            Ok(self.state.storage.cancel_all(cancel.maker, None, cancel.timestamp).await?)
        })
        .await
    }

    fn check_cutoff(&self, timestamp: u64) -> Result<(), BookError> {
        if timestamp > Self::now() + MAX_TIMESTAMP_LEAD {
            return Err(BookError::invalid(format!(
                "cancel timestamp is more than {MAX_TIMESTAMP_LEAD} seconds ahead"
            )));
        }
        Ok(())
    }

    async fn verify_cancel(&self, request: &CancelRequest<'_>) -> Result<(), BookError> {
        let block = self.snapshot().await?;
        match self.state.chain.verify_cancel(request, block).await {
            Ok(()) => Ok(()),
            Err(CancelError::BadSignature) => {
                Err(BookError::invalid("cancel is not signed by the maker"))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Chain, Exchange, operator, live order count, last event sequence, unresolved
    /// settlements, recovery worker status, and backstop status. Two storage round trips
    /// (three with a backstop, for the permit counts) and no chain calls; answers during
    /// shutdown (with `ready: false`) until the read permits drain.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn get_capabilities(&self) -> Result<Capabilities, BookError> {
        self.limited(&self.state.read_slots, async {
            let state = &*self.state;
            let now = Self::now();
            let counts = state.storage.book_counts().await?;
            let unresolved = state.storage.unresolved_summary().await?;
            let backstop = match &state.backstop {
                None => CapabilitiesBackstop::default(),
                Some(backstop) => {
                    let permits = state.storage.permit_counts().await?;
                    CapabilitiesBackstop {
                        permits: CapabilitiesBackstopPermits {
                            consumed: permits.consumed,
                            expired: permits.expired,
                            issued: permits.issued,
                        },
                        ..backstop.get_capabilities()
                    }
                }
            };
            Ok(Capabilities {
                backstop,
                chain_id: state.chain_id,
                exchange: *state.exchange.address(),
                operator: state.operator.address(),
                orders: counts.orders,
                ready: state.ready.load(Ordering::Acquire),
                recovery: state.recovery.snapshot(),
                sequence: counts.sequence,
                settlements: CapabilitiesSettlements {
                    mined: unresolved.mined,
                    oldest_pending_age: unresolved
                        .oldest_pending_committed_at
                        .map(|committed_at| now.saturating_sub(committed_at)),
                    pending: unresolved.pending,
                    retrying: unresolved.retrying,
                },
                timestamp: now,
            })
        })
        .await
    }
}

/// Semaphore permits for a validated concurrency limit.
fn permits(count: u32) -> usize {
    usize::try_from(count).unwrap_or(Semaphore::MAX_PERMITS)
}

/// The durable row for a signed permit covering the taker order `order_hash`. The storage
/// boundary: the amounts are stored raw, `is_buy` names their assets.
fn new_permit(permit: &IssuedPermit, order_hash: B256) -> NewPermit {
    NewPermit {
        policy: permit.policy,
        pool: permit.pool,
        trader: permit.trader,
        nonce: permit.nonce,
        order_hash,
        is_buy: permit.side == Side::Buy,
        outcome: permit.outcome,
        amount: permit.amount.raw(),
        minimum: permit.minimum_output.raw(),
        quoted_output: permit.quoted_output.raw(),
        deadline: permit.deadline,
        issued_at: permit.issued_at,
        generation: permit.generation,
        policy_epoch: permit.policy_epoch,
        block_hash: permit.block_hash,
        authorization: permit.authorization.clone(),
    }
}

#[derive(Default)]
struct Levels {
    bids: LevelMap,
    asks: LevelMap,
}

/// Aggregated size per price with overflow-checked accumulation.
#[derive(Default)]
struct LevelMap(std::collections::BTreeMap<U256, U256>);

impl LevelMap {
    /// Add `size` at `price`; `None` leaves the level unchanged when the total overflows.
    fn add(&mut self, price: U256, size: U256) -> Option<()> {
        let total = self.0.get(&price).copied().unwrap_or_default().checked_add(size)?;
        self.0.insert(price, total);
        Some(())
    }
}

impl From<Levels> for PriceLevels {
    fn from(levels: Levels) -> Self {
        Self {
            asks: levels
                .asks
                .0
                .into_iter()
                .map(|(price, size)| PriceLevel { price, size })
                .collect(),
            bids: levels
                .bids
                .0
                .into_iter()
                .rev()
                .map(|(price, size)| PriceLevel { price, size })
                .collect(),
        }
    }
}

fn page(parameters: &PageParameters) -> Result<Page, BookError> {
    if parameters.limit == 0 || parameters.limit > MAX_LIMIT {
        return Err(BookError::invalid(format!("limit must be between 1 and {MAX_LIMIT}")));
    }
    let index = match parameters.index {
        Some(index) if index > i64::MAX as u64 => {
            return Err(BookError::invalid("index is out of range"));
        }
        Some(index) => Some(index as i64),
        None => None,
    };
    Ok(Page {
        index,
        limit: parameters.limit as i64,
        ascending: parameters.sort == SortDirection::Asc,
    })
}
