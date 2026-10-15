//! Settlement recovery: rebroadcast exact bytes, fee-bump stuck envelopes, track mined
//! receipts, apply finality once, and resolve issued backstop permits from finalized state.
//!
//! Each pass visits every unresolved settlement in three steps: gather what storage and the
//! chain report, [`decide`](decide::decide) the one transition that follows (pure), and
//! apply it. One instance per chain and Exchange runs passes at a time, elected through a
//! [`RecoveryLease`]; every write the worker makes names the envelope it decided on and is
//! refused if another writer advanced the settlement first.

mod decide;

use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use tokio::{sync::watch, task::JoinHandle};

use self::decide::{Evidence, Observed, Policy, Transition};
use super::{
    BookError, BookService,
    admission::{self, MakerVerdict, Stale},
};
use crate::{
    backstop::BackstopError,
    metrics::{self, BackstopPermitOutcome, BroadcastResult, SettlementEvent},
    operator::{OperatorError, ReceiptStatus, SignedSubmission},
    storage::{
        Envelope, NewEnvelope, PermitRecord, PermitStatus, RecoveryLease, SettlementConflict,
        SettlementRecord, SettlementStatus, StorageError, StoredOrder,
    },
    types::rpc::{CapabilitiesRecovery, OrderStatus},
};

/// Issued backstop permits examined per recovery pass, oldest first.
const PERMIT_BATCH: usize = 256;
/// Share of the pass deadline one settlement may spend before the pass moves on. A chain
/// endpoint that hangs on one lookup then costs one settlement, not every later nonce.
const SETTLEMENT_DEADLINE_DIVISOR: u32 = 4;

/// Process-local recovery worker statistics for `orderbook_getCapabilities`. Zero means "never".
#[derive(Debug, Default)]
pub(super) struct RecoveryStats {
    /// Whether this process holds the recovery lease.
    owner: AtomicBool,
    /// Unix seconds when the last pass finished.
    last_pass_at: AtomicU64,
    /// Duration of the last pass in milliseconds.
    last_pass_duration_ms: AtomicU64,
    /// Unix seconds of the last pass that logged an error or exceeded its deadline.
    last_error_at: AtomicU64,
    /// Failed send attempts since the process started.
    broadcast_failures: AtomicU64,
}

impl RecoveryStats {
    pub(super) fn snapshot(&self) -> CapabilitiesRecovery {
        let last_pass_at = self.last_pass_at.load(Ordering::Relaxed);
        CapabilitiesRecovery {
            owner: self.owner.load(Ordering::Relaxed),
            broadcast_failures: self.broadcast_failures.load(Ordering::Relaxed),
            last_error_at: nonzero(self.last_error_at.load(Ordering::Relaxed)),
            last_pass_at: nonzero(last_pass_at),
            last_pass_duration_ms: (last_pass_at != 0)
                .then(|| self.last_pass_duration_ms.load(Ordering::Relaxed)),
        }
    }

    fn note_owner(&self, owner: bool) {
        self.owner.store(owner, Ordering::Relaxed);
    }

    fn note_pass(&self, finished_at: u64, duration: Duration) {
        self.last_pass_duration_ms
            .store(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.last_pass_at.store(finished_at, Ordering::Relaxed);
    }

    fn note_error(&self, now: u64) {
        self.last_error_at.store(now, Ordering::Relaxed);
    }

    fn note_broadcast_failure(&self) {
        self.broadcast_failures.fetch_add(1, Ordering::Relaxed);
    }
}

fn nonzero(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

/// Whether a storage error is a lost compare-and-set: another writer advanced the
/// settlement between this worker's read and its write. The next pass re-reads it.
fn superseded(error: &BookError) -> bool {
    matches!(
        error,
        BookError::Storage(StorageError::SettlementConflict(SettlementConflict::Superseded(_)))
    )
}

impl BookService {
    fn policy(&self) -> Policy {
        Policy {
            poll_interval: self.state.poll_interval,
            stuck_after: self.state.stuck_after,
            max_fee_bumps: self.state.max_fee_bumps,
            max_receipt_misses: self.state.max_receipt_misses,
            started_at: self.state.started_at,
        }
    }

    /// Send a committed settlement's current bytes. Errors (including an already-known
    /// transaction) leave the outcome uncertain; the recovery tick owns retries. Every send
    /// attempt is counted on the envelope, best effort.
    #[tracing::instrument(
        skip_all,
        fields(settlement = %record.transaction_hash, nonce = record.nonce, attempt = record.attempt)
    )]
    pub(super) async fn broadcast(&self, record: &SettlementRecord) -> Result<(), BookError> {
        let result = self
            .state
            .chain
            .broadcast(&SignedSubmission {
                hash: record.transaction_hash,
                raw_transaction: record.raw_transaction.clone(),
                nonce: record.nonce,
            })
            .await;
        if let Err(error) =
            self.state.storage.note_broadcast(record.transaction_hash, Self::now()).await
        {
            tracing::debug!(%error, "Could not record broadcast attempt");
        }
        match &result {
            Ok(()) => {
                metrics::broadcast(BroadcastResult::Ok);
                tracing::debug!("Settlement broadcast");
            }
            Err(error) => {
                metrics::broadcast(BroadcastResult::Error);
                self.state.recovery.note_broadcast_failure();
                tracing::debug!(%error, "Settlement broadcast failed");
            }
        }
        result?;
        Ok(())
    }

    /// Advance one unresolved settlement by what the chain currently reports: gather the
    /// evidence, [`decide`](decide::decide) the transition, apply it.
    ///
    /// Receipts are checked for the current envelope first and then every older one, because
    /// a fee bump can race inclusion of the bytes it replaced. With no receipt anywhere, only
    /// a *different* finalized transaction at the nonce abandons the settlement. Otherwise the
    /// current bytes are rebroadcast (subject to backoff), or replaced by a fee-bumped
    /// envelope once they have been unmined for `stuck_after` and the bump budget and fee cap
    /// allow it.
    #[tracing::instrument(
        skip_all,
        fields(settlement = %record.transaction_hash, nonce = record.nonce, attempt = record.attempt)
    )]
    async fn reconcile(&self, record: SettlementRecord) -> Result<(), BookError> {
        let envelopes = self.state.storage.envelopes(record.transaction_hash).await?;
        let evidence = self.gather(&record, &envelopes).await?;
        let observed = Observed::of(&record, &envelopes);
        let transition = decide::decide(&self.policy(), &observed, evidence, Self::now());
        tracing::debug!(?transition, "Settlement transition decided");
        self.apply(transition, &record, &envelopes).await
    }

    /// Ask the chain about every envelope of `record`, current first, stopping at the first
    /// receipt. Without one, classify the nonce.
    async fn gather(
        &self,
        record: &SettlementRecord,
        envelopes: &[Envelope],
    ) -> Result<Evidence, BookError> {
        let chain = &self.state.chain;
        let mut hashes = vec![record.transaction_hash];
        hashes.extend(
            envelopes
                .iter()
                .rev()
                .map(|envelope| envelope.transaction_hash)
                .filter(|hash| *hash != record.transaction_hash),
        );
        for hash in &hashes {
            match chain.receipt_status(*hash).await? {
                ReceiptStatus::Finalized(outcome) => {
                    return Ok(Evidence::Finalized { hash: *hash, outcome });
                }
                ReceiptStatus::Mined(outcome) => {
                    return Ok(Evidence::Mined { hash: *hash, outcome });
                }
                ReceiptStatus::Unknown => {}
            }
        }
        Ok(Evidence::NoReceipt(chain.nonce_owner(record.nonce, &hashes).await?))
    }

    /// Perform one decided transition. Storage writes name the envelope the decision was
    /// made from; a lost race ([`SettlementConflict::Superseded`]) is logged and left for the
    /// next pass to re-read, never retried blind.
    async fn apply(
        &self,
        transition: Transition,
        record: &SettlementRecord,
        envelopes: &[Envelope],
    ) -> Result<(), BookError> {
        let storage = &self.state.storage;
        match transition {
            Transition::Finalize { hash, outcome } => {
                storage
                    .finalize(
                        hash,
                        outcome.success,
                        outcome.block_number,
                        outcome.block_hash,
                        Self::now(),
                    )
                    .await?;
                let event = if outcome.success {
                    SettlementEvent::Confirmed
                } else {
                    SettlementEvent::Failed
                };
                metrics::settlement(event);
                tracing::info!(
                    envelope = %hash,
                    block_number = outcome.block_number,
                    success = outcome.success,
                    "Settlement finalized"
                );
                if !outcome.success {
                    self.blame(record).await;
                }
                Ok(())
            }
            Transition::MarkMined { hash, receipt } => {
                storage.mark_mined(hash, receipt).await?;
                // A receipt seen again after misses, or moved by a reorg, refreshes the
                // record but is not a second inclusion for the metrics.
                if record.status != SettlementStatus::Mined {
                    metrics::settlement(SettlementEvent::Mined);
                }
                tracing::info!(
                    envelope = %hash,
                    block_number = receipt.block_number,
                    success = receipt.success,
                    "Settlement mined; awaiting finality"
                );
                Ok(())
            }
            Transition::Hold => Ok(()),
            Transition::Abandon { consumed_by, block_number } => {
                tracing::warn!(
                    %consumed_by,
                    block_number,
                    "Settlement nonce consumed by another finalized transaction; abandoning"
                );
                storage.abandon(record.transaction_hash, Self::now()).await?;
                metrics::settlement(SettlementEvent::Abandoned);
                Ok(())
            }
            Transition::AwaitReceipt => {
                // Finalized but the receipt has not surfaced from this endpoint yet. Do not
                // rebroadcast and do not touch the status; the next pass classifies it once
                // the receipt is visible.
                tracing::debug!("Settlement finalized but receipt not yet visible; waiting");
                Ok(())
            }
            Transition::NoteReceiptMiss => {
                let noted = storage.note_receipt_miss(record.transaction_hash).await?;
                tracing::info!(
                    misses = noted.receipt_misses,
                    threshold = self.state.max_receipt_misses,
                    "Mined settlement receipt not visible; counted"
                );
                Ok(())
            }
            Transition::Unmine => {
                // A receipt missing for several passes means a reorg dropped the transaction.
                // Resend the exact bytes even if recording the status change fails:
                // inclusion is what unblocks every later nonce. Neither the stuck clock nor
                // the backoff is consulted; the bytes were acceptable to the chain once and
                // may be re-included from the pool.
                match storage.mark_unmined(record.transaction_hash).await.map_err(BookError::from) {
                    Ok(_) => tracing::info!("Settlement receipt vanished; unmined again"),
                    Err(error) if superseded(&error) => {
                        tracing::debug!(%error, "Settlement advanced by another writer; not resent");
                        return Ok(());
                    }
                    Err(error) => tracing::warn!(%error, "Could not record dropped receipt"),
                }
                self.broadcast(record).await
            }
            Transition::Bump { rebroadcast_if_failed } => {
                match self.bump(record, envelopes).await {
                    Ok(replaced) => return self.broadcast(&replaced).await,
                    Err(error) if superseded(&error) => {
                        tracing::debug!(%error, "Settlement advanced by another writer; not bumped");
                        return Ok(());
                    }
                    Err(BookError::Operator(OperatorError::FeeCap(fees))) => {
                        tracing::warn!(
                            required = fees.required,
                            cap = fees.cap,
                            "Settlement is stuck but a fee bump would exceed the cap; rebroadcasting unchanged"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Fee bump failed; rebroadcasting the current bytes");
                    }
                }
                if rebroadcast_if_failed {
                    self.broadcast(record).await
                } else {
                    self.skip_rebroadcast(record);
                    Ok(())
                }
            }
            Transition::Rebroadcast => self.broadcast(record).await,
            Transition::Wait => {
                self.skip_rebroadcast(record);
                Ok(())
            }
        }
    }

    fn skip_rebroadcast(&self, record: &SettlementRecord) {
        metrics::broadcast(BroadcastResult::Skipped);
        tracing::debug!(
            settlement = %record.transaction_hash,
            nonce = record.nonce,
            attempt = record.attempt,
            "Rebroadcast skipped; backoff has not elapsed"
        );
    }

    /// After a finalized revert returned the settlement's parties to the book, ask the chain
    /// which of them it no longer accepts and close those: a party the Exchange reports
    /// filled is `matched`; one it rejects (unfunded, unapproved, bad signature, disabled
    /// module) is `invalid`. A party that validates at the current head stays live, so a
    /// maker whose balance came back keeps its place, and a party that is no longer live
    /// (an immediate taker, already cancelled) is not consulted. This is Better Infra's
    /// blame step without its re-plan: reopened orders that still cross are matched by the
    /// next submission. Best effort: a chain or storage failure, or a paused Exchange, is
    /// logged and the recovery pass continues.
    async fn blame(&self, record: &SettlementRecord) {
        let state = &*self.state;
        let settlement = record.transaction_hash;
        let module = record.condition().module();
        let hashes = std::iter::once(record.plan.taker.order.id)
            .chain(record.plan.makers.iter().map(|fill| fill.order_id));
        let verdicts = async {
            let now = Self::now();
            let mut live: Vec<StoredOrder> = Vec::new();
            for hash in hashes {
                if let Some(stored) = state.storage.get(hash).await?
                    && stored.status_at(now) == OrderStatus::Live
                {
                    live.push(stored);
                }
            }
            let mut stale = Stale::default();
            if live.is_empty() {
                return Ok::<_, BookError>(stale);
            }
            // The latest head is at or after the finalized receipt; a party drained before
            // the revert and refunded since validates again and is not blamed.
            let block = self.snapshot().await?;
            let token_id = record.plan.taker.order.token_id;
            let context = state.exchange.block_context(state.chain_id, block, token_id).await?;
            if context.paused() {
                tracing::debug!(%settlement, "Exchange is paused; parties are not re-validated");
                return Ok(stale);
            }
            for stored in live {
                let id = stored.record.id;
                let result = state.exchange.validate(stored.record.order, &context).await;
                match admission::classify_maker(result, module) {
                    Ok(MakerVerdict::Valid(_)) => {}
                    Ok(MakerVerdict::Matched) => stale.matched.push(id),
                    Ok(MakerVerdict::Invalid) => stale.invalid.push(id),
                    Err(error) => tracing::debug!(
                        %error,
                        %settlement,
                        order = %id,
                        "Could not re-validate a party of a reverted settlement; left live"
                    ),
                }
            }
            Ok(stale)
        };
        match verdicts.await {
            Ok(stale) if stale.is_empty() => {
                tracing::debug!(%settlement, "Every live party of the reverted settlement still validates");
            }
            Ok(stale) => {
                tracing::info!(
                    %settlement,
                    matched = ?stale.matched,
                    invalid = ?stale.invalid,
                    "Closing parties the chain no longer accepts after a reverted settlement"
                );
                if self.close_stale(&stale).await {
                    metrics::blamed(OrderStatus::Matched, stale.matched.len());
                    metrics::blamed(OrderStatus::Invalid, stale.invalid.len());
                }
            }
            Err(error) => tracing::warn!(
                %error,
                %settlement,
                "Could not re-validate the parties of a reverted settlement; left as reopened"
            ),
        }
    }

    /// Sign, persist, and return a fee-bumped replacement for `record`. The new envelope is
    /// committed before the caller broadcasts it, so a crash between the two leaves bytes the
    /// next pass can resend. Fees outbid every envelope of the settlement, not only the
    /// current one, so the replacement is accepted even if an older envelope with higher fees
    /// became current again after a reorg.
    #[tracing::instrument(
        skip_all,
        fields(settlement = %record.transaction_hash, nonce = record.nonce, attempt = record.attempt)
    )]
    async fn bump(
        &self,
        record: &SettlementRecord,
        envelopes: &[Envelope],
    ) -> Result<SettlementRecord, BookError> {
        let operator = &self.state.operator;
        let previous = envelopes.iter().fold(record.fees, |fees, envelope| fees.max(envelope.fees));
        let estimate = self.state.chain.estimate_bump(record).await?;
        let bumped =
            operator.bump(record, &previous, &estimate, self.state.max_fee_per_gas).await?;
        let replaced = self
            .state
            .storage
            .replace_envelope(
                record.transaction_hash,
                NewEnvelope {
                    transaction_hash: bumped.submission.hash,
                    raw_transaction: bumped.submission.raw_transaction,
                    fees: bumped.fees,
                    created_at: Self::now(),
                },
            )
            .await?;
        metrics::settlement(SettlementEvent::Bumped);
        tracing::info!(
            replacement = %replaced.transaction_hash,
            replacement_attempt = replaced.attempt,
            max_fee_per_gas = replaced.fees.max_fee_per_gas,
            max_priority_fee_per_gas = replaced.fees.max_priority_fee_per_gas,
            "Replaced stuck settlement envelope with a fee bump"
        );
        Ok(replaced)
    }

    /// Resolve issued backstop permits against finalized chain state, oldest first, at most
    /// [`PERMIT_BATCH`] per pass. Every read is pinned to the finalized block `F` (the same
    /// head the settlement finality logic uses): `nonces(trader)@F > nonce` is `consumed`;
    /// otherwise `timestamp(F) > deadline`, or a `generation(pool)@F` or `policyEpoch@F`
    /// other than the one signed, is `expired`. A permit the chain has not yet decided stays
    /// `issued`. Returns the number of permits that could not be examined; failures are
    /// logged and never fail the pass. Nothing runs without a configured backstop.
    async fn resolve_permits(&self) -> u32 {
        let state = &*self.state;
        let Some(backstop) = &state.backstop else {
            return 0;
        };
        let examined = async {
            let permits = state.storage.issued_permits(PERMIT_BATCH).await?;
            if permits.is_empty() {
                return Ok::<_, BookError>(0);
            }
            let Some(finalized) = state.chain.finalized_block().await? else {
                tracing::debug!("No finalized block; backstop permits left issued");
                return Ok(0);
            };
            let mut errors = 0u32;
            for permit in permits {
                let verdict = async {
                    let evidence = state
                        .chain
                        .permit_evidence(backstop.policy(), &permit, finalized.hash)
                        .await?;
                    if evidence.nonce > permit.nonce {
                        return Ok(Some(PermitStatus::Consumed));
                    }
                    if finalized.timestamp > permit.deadline {
                        return Ok(Some(PermitStatus::Expired));
                    }
                    if evidence.generation != permit.generation
                        || evidence.policy_epoch != permit.policy_epoch
                    {
                        return Ok(Some(PermitStatus::Expired));
                    }
                    Ok::<_, BackstopError>(None)
                };
                match verdict.await {
                    Ok(Some(status)) => {
                        if let Err(error) = self.resolve_permit(&permit, status).await {
                            errors += 1;
                            tracing::warn!(%error, pool = %permit.pool, trader = %permit.trader, nonce = %permit.nonce, "Could not record backstop permit resolution; will retry");
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        errors += 1;
                        tracing::warn!(%error, pool = %permit.pool, trader = %permit.trader, nonce = %permit.nonce, "Could not examine backstop permit; will retry");
                    }
                }
            }
            Ok(errors)
        };
        let mut errors = match examined.await {
            Ok(errors) => errors,
            Err(error) => {
                tracing::warn!(%error, "Backstop permit pass failed; will retry");
                1
            }
        };
        match state.storage.permit_counts().await {
            Ok(counts) => metrics::backstop_unresolved(counts.issued),
            Err(error) => {
                errors += 1;
                tracing::warn!(%error, "Cannot count issued backstop permits");
            }
        }
        errors
    }

    /// Move one permit out of `issued` and record the transition, once.
    async fn resolve_permit(
        &self,
        permit: &PermitRecord,
        status: PermitStatus,
    ) -> Result<(), BookError> {
        let resolved = self
            .state
            .storage
            .resolve_permit(permit.pool, permit.trader, permit.nonce, status, Self::now())
            .await?;
        if !resolved {
            return Ok(());
        }
        let outcome = match status {
            PermitStatus::Consumed => BackstopPermitOutcome::Consumed,
            // `resolve_permit` refuses `Issued`; only the two terminal states reach here.
            PermitStatus::Expired | PermitStatus::Issued => BackstopPermitOutcome::Expired,
        };
        metrics::backstop_permit(outcome);
        tracing::info!(
            pool = %permit.pool,
            trader = %permit.trader,
            nonce = %permit.nonce,
            order = %permit.order_hash,
            status = status.as_str(),
            "Backstop permit resolved"
        );
        Ok(())
    }

    /// One recovery pass. Settlements are visited in nonce order so rebroadcasts reach the
    /// pool in the order the chain can include them. Each is handled independently, within
    /// its own share of the pass deadline, so a failure or a hanging lookup on one cannot
    /// stall the others; reservations are only released by finalized receipts or proven
    /// nonce consumption. Issued backstop permits are then resolved from finalized state.
    /// The pass ends by refreshing the unresolved gauges and the health statistics.
    #[tracing::instrument(skip_all)]
    async fn recover(&self) {
        let started = Instant::now();
        let _timer = metrics::Timer::start(metrics::RECOVERY_PASS_SECONDS);
        let mut errors = 0u32;
        let unresolved = match self.state.storage.unresolved_settlements().await {
            Ok(unresolved) => unresolved,
            Err(error) => {
                tracing::warn!(%error, "Cannot list unresolved settlements; will retry");
                self.state.recovery.note_error(Self::now());
                return;
            }
        };
        let visited = unresolved.len();
        let deadline = self.state.timeout / SETTLEMENT_DEADLINE_DIVISOR;
        for record in unresolved {
            let hash = record.transaction_hash;
            match tokio::time::timeout(deadline, self.reconcile(record)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    errors += 1;
                    tracing::warn!(%error, %hash, "Settlement remains unresolved; recovery will retry");
                }
                Err(_) => {
                    errors += 1;
                    tracing::warn!(%hash, ?deadline, "Settlement reconciliation timed out; recovery will retry");
                }
            }
        }
        if let Err(error) = self.state.storage.expire_orders(Self::now()).await {
            errors += 1;
            tracing::warn!(%error, "Expiration sweep failed; will retry");
        }
        errors += self.resolve_permits().await;
        match self.state.storage.unresolved_summary().await {
            Ok(summary) => metrics::unresolved(&summary),
            Err(error) => {
                errors += 1;
                tracing::warn!(%error, "Cannot summarize unresolved settlements");
            }
        }
        let now = Self::now();
        if errors > 0 {
            self.state.recovery.note_error(now);
        }
        self.state.recovery.note_pass(now, started.elapsed());
        tracing::debug!(
            visited,
            errors,
            duration_ms = started.elapsed().as_millis() as u64,
            "Recovery pass finished"
        );
    }

    /// Run one recovery pass now, without the lease or the pass deadline the periodic worker
    /// applies. For embedders driving recovery themselves and for tests; a service started
    /// through [`OrderBookService`](crate::OrderBookService) must not also call this, since
    /// the lease is what keeps two workers from racing.
    pub async fn recover_once(&self) {
        self.recover().await;
    }

    /// Hold the recovery lease across passes: confirm a held lease is still alive, or try to
    /// acquire one. Returns whether this instance may run a pass now. Ownership changes are
    /// logged once, at the edge.
    async fn ensure_lease(
        &self,
        lease: &mut Option<RecoveryLease>,
        standing_by: &mut bool,
    ) -> bool {
        if let Some(held) = lease.as_mut()
            && let Err(error) = held.check().await
        {
            tracing::warn!(%error, "Recovery lease connection lost; another instance may take over");
            *lease = None;
            self.state.recovery.note_owner(false);
        }
        if lease.is_some() {
            return true;
        }
        // Acquire on a task of its own: if this future is dropped mid-query (deadline or
        // shutdown), the task still completes and drops the lease it won, which closes the
        // connection and releases the lock. Dropping the query itself could hand a locked
        // connection back to the pool, where the lock would outlive every owner.
        let storage = self.state.storage.clone();
        let attempt = tokio::spawn(async move { storage.try_lock_recovery().await });
        let acquired = match attempt.await {
            Ok(acquired) => acquired,
            Err(join) => Err(StorageError::Database(sqlx::Error::Protocol(join.to_string()))),
        };
        match acquired {
            Ok(Some(acquired)) => {
                tracing::info!("Recovery lease acquired; this instance owns recovery");
                *lease = Some(acquired);
                *standing_by = false;
                self.state.recovery.note_owner(true);
                true
            }
            Ok(None) => {
                if !*standing_by {
                    tracing::info!("Another instance owns recovery; standing by");
                    *standing_by = true;
                }
                false
            }
            Err(error) => {
                tracing::warn!(%error, "Cannot acquire recovery lease; will retry");
                self.state.recovery.note_error(Self::now());
                false
            }
        }
    }

    /// Start the periodic recovery worker. Passes run only while this instance holds the
    /// recovery lease for its chain and Exchange; without it the worker keeps polling for
    /// the lease and otherwise stands by.
    pub(crate) fn start_recovery(&self) -> RecoveryTask {
        let interval = self.state.poll_interval;
        let book = self.clone();
        let (stop, mut cancellation) = watch::channel(false);
        let (finished, completion) = watch::channel(());
        let task = tokio::spawn(async move {
            // Dropping this sender also reports panic or cancellation to the service supervisor.
            let _finished = finished;
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut lease: Option<RecoveryLease> = None;
            let mut standing_by = false;
            loop {
                tokio::select! {
                    _ = cancellation.changed() => break,
                    _ = ticks.tick() => {}
                }
                let owner = tokio::select! {
                    _ = cancellation.changed() => break,
                    result = tokio::time::timeout(
                        book.state.timeout,
                        book.ensure_lease(&mut lease, &mut standing_by),
                    ) => match result {
                        Ok(owner) => owner,
                        Err(_) => {
                            // A lease whose connection stopped answering is not one to keep:
                            // dropping it closes the connection and the lock with it.
                            lease = None;
                            book.state.recovery.note_owner(false);
                            book.state.recovery.note_error(Self::now());
                            tracing::warn!("Recovery lease check timed out; pass skipped");
                            false
                        }
                    }
                };
                if !owner {
                    continue;
                }
                tokio::select! {
                    _ = cancellation.changed() => break,
                    result = tokio::time::timeout(book.state.timeout, book.recover()) => {
                        if result.is_err() {
                            book.state.recovery.note_error(Self::now());
                            tracing::warn!("Settlement recovery deadline exceeded; reservations retained");
                        }
                    }
                }
            }
            if let Some(lease) = lease.take() {
                book.state.recovery.note_owner(false);
                if let Err(error) = lease.release().await {
                    tracing::debug!(%error, "Recovery lease released by closing its connection");
                }
            }
        });
        RecoveryTask { task, stop, completion }
    }
}

/// Owned worker. Dropping a service cannot leave its submitter running in the background.
#[derive(Debug)]
pub(crate) struct RecoveryTask {
    task: JoinHandle<()>,
    stop: watch::Sender<bool>,
    completion: watch::Receiver<()>,
}

impl RecoveryTask {
    pub(crate) async fn stopped(&self) {
        let _ = self.completion.clone().changed().await;
    }

    pub(crate) async fn stop(&mut self) -> Result<(), tokio::task::JoinError> {
        let _ = self.stop.send(true);
        (&mut self.task).await
    }
}

impl Drop for RecoveryTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_stats_report_none_before_the_first_pass() {
        let stats = RecoveryStats::default();
        assert_eq!(stats.snapshot(), CapabilitiesRecovery::default());
        stats.note_owner(true);
        stats.note_broadcast_failure();
        stats.note_pass(1_700_000_000, Duration::from_millis(42));
        stats.note_error(1_700_000_001);
        assert_eq!(
            stats.snapshot(),
            CapabilitiesRecovery {
                owner: true,
                broadcast_failures: 1,
                last_error_at: Some(1_700_000_001),
                last_pass_at: Some(1_700_000_000),
                last_pass_duration_ms: Some(42),
            }
        );
    }
}
