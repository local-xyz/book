//! Protocol reads beyond orders and depth: capabilities, health, candles, trade lookups, and
//! the maker authorization that reveals an order's signature to its maker.

use std::sync::atomic::Ordering;

use alloy::primitives::{Address, U256};
use book_types::SHARE;

use super::{
    BookError, BookService,
    candles::{Candles, Fill},
    page, summaries,
};
use crate::{
    cancel::{CancelError, CancelRequest},
    exchange::ExchangeError,
    rpc::settlement_statuses,
    storage::{SettlementRecord, TradeFilter},
    types::rpc::{
        Authorization, Candle, Capabilities, CapabilitiesPool, GetCandlesParameters,
        GetCapabilitiesResponse, GetSummariesParameters, GetSummariesResponse, GetTradesParameters,
        Health, HealthAccount, HealthBackstop, HealthBackstopPermits, HealthDiagnostics,
        HealthPool, HealthSettlements, Limits, MAX_LIMIT, MAX_TIMESTAMP_LEAD, SUMMARY_WINDOW,
        Summary,
    },
};

/// The limits every order shape is held to before any chain call
/// (`book_core::Engine::rest`, run by `check_shape`): a price strictly between zero and one
/// on the six-decimal grid, a positive whole number of shares, and so at least one
/// collateral unit. Live orders are capped per condition, not per maker, so
/// `maxLiveOrders` is absent.
pub(crate) fn limits() -> Limits {
    Limits {
        max_live_orders: None,
        max_price: U256::from(SHARE - 1),
        min_collateral: U256::from(1),
        min_price: U256::from(1),
        min_shares: U256::from(SHARE),
    }
}

impl BookService {
    /// This chain's configuration, keyed by hex chain id; empty when `chain_ids` is given
    /// and does not include it. No I/O: everything is fixed at startup.
    pub(crate) fn capabilities(&self, chain_ids: Option<&[u64]>) -> GetCapabilitiesResponse {
        let state = &*self.state;
        let mut response = GetCapabilitiesResponse::new();
        if chain_ids.is_some_and(|chain_ids| !chain_ids.contains(&state.chain_id)) {
            return response;
        }
        let settler = state.operator.address();
        let pools = state.backstop.as_ref().map_or_else(Vec::new, |backstop| {
            backstop
                .registered()
                .into_iter()
                .map(|info| CapabilitiesPool {
                    address: info.pool,
                    condition_id: info.condition,
                    settler,
                })
                .collect()
        });
        response.insert(
            format!("{:#x}", state.chain_id),
            Capabilities {
                contracts: state.contracts,
                limits: limits(),
                operators: vec![settler],
                pools,
            },
        );
        response
    }

    /// What changes while the service runs, read at the latest block: the operator's
    /// collateral, each pool's funding and pause flag, live orders, unresolved settlements,
    /// and the operator diagnostics. Answers during shutdown, with `halted: true`, until the
    /// read permits drain.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn health(&self) -> Result<Health, BookError> {
        self.limited(&self.state.read_slots, async {
            let state = &*self.state;
            let operator = state.operator.address();
            let block = self.snapshot().await?;
            let float = state
                .chain
                .collateral_balance(state.contracts.collateral_token, operator, block)
                .await
                .map_err(ExchangeError::from)?;
            let pools = match &state.backstop {
                None => Vec::new(),
                Some(backstop) => futures::future::try_join_all(
                    backstop.registered().into_iter().map(|info| async move {
                        let status = state.chain.pool_status(info.pool, block).await?;
                        Ok::<_, alloy::contract::Error>(HealthPool {
                            address: info.pool,
                            condition_id: info.condition,
                            funded: status.funded,
                            paused: status.paused,
                            settler: operator,
                        })
                    }),
                )
                .await
                .map_err(ExchangeError::from)?,
            };
            let now = Self::now();
            let counts = state.storage.book_counts().await?;
            let unresolved = state.storage.unresolved_summary().await?;
            let backstop = match &state.backstop {
                None => HealthBackstop::default(),
                Some(backstop) => {
                    let permits = state.storage.permit_counts().await?;
                    HealthBackstop {
                        permits: HealthBackstopPermits {
                            consumed: permits.consumed,
                            expired: permits.expired,
                            issued: permits.issued,
                        },
                        ..backstop.diagnostics()
                    }
                }
            };
            Ok(Health {
                accounts: vec![HealthAccount { address: operator, float }],
                float,
                halted: !state.ready.load(Ordering::Acquire),
                operator,
                orders: counts.orders,
                pending: unresolved.pending + unresolved.retrying + unresolved.mined,
                pools,
                sequence: counts.sequence,
                timestamp: now,
                diagnostics: Some(HealthDiagnostics {
                    backstop,
                    recovery: state.recovery.snapshot(),
                    settlements: HealthSettlements {
                        mined: unresolved.mined,
                        oldest_pending_age: unresolved
                            .oldest_pending_committed_at
                            .map(|committed_at| now.saturating_sub(committed_at)),
                        pending: unresolved.pending,
                        retrying: unresolved.retrying,
                    },
                }),
            })
        })
        .await
    }

    /// Candles over the condition's confirmed trades; see [`super::candles`]. One query,
    /// streamed newest first and abandoned once `limit` candles are complete.
    #[tracing::instrument(
        skip_all,
        fields(condition = %parameters.condition_id.0, interval = ?parameters.interval)
    )]
    pub(crate) async fn candles(
        &self,
        parameters: GetCandlesParameters,
    ) -> Result<Vec<Candle>, BookError> {
        if parameters.limit == 0 || parameters.limit > MAX_LIMIT {
            return Err(BookError::invalid(format!("limit must be between 1 and {MAX_LIMIT}")));
        }
        let mut candles = Candles::new(
            parameters.interval.seconds(),
            parameters.before,
            usize::try_from(parameters.limit).unwrap_or(usize::MAX),
        );
        self.bounded(&self.state.read_slots, async {
            let until = candles.until();
            self.state
                .storage
                .scan_confirmed(parameters.condition_id, until, |timestamp, record| {
                    candles.push(Fill::from_record(timestamp, &record))
                })
                .await?;
            Ok(candles.finish())
        })
        .await
    }

    /// Per-condition summaries on the YES axis over the trailing [`SUMMARY_WINDOW`]: the
    /// best folded quotes over live orders, and the last price, window-opening price, taker
    /// volume, and hourly trend over confirmed trades, each condition's walk stopping at the
    /// first trade at or before the window (see [`super::summaries`]). Named conditions
    /// answer in their given order, a quiet summary for one the book never saw; otherwise
    /// every condition with a live order or a trade inside the window answers, by condition
    /// id.
    #[tracing::instrument(skip_all, fields(conditions = ?parameters.condition_ids.as_ref().map(Vec::len)))]
    pub(crate) async fn summaries(
        &self,
        parameters: GetSummariesParameters,
    ) -> Result<GetSummariesResponse, BookError> {
        if parameters.condition_ids.as_ref().is_some_and(|ids| ids.len() as u64 > MAX_LIMIT) {
            return Err(BookError::invalid(format!(
                "conditionIds must name at most {MAX_LIMIT} conditions"
            )));
        }
        self.bounded(&self.state.read_slots, async {
            let now = Self::now();
            let cutoff = now.saturating_sub(SUMMARY_WINDOW);
            let conditions = match parameters.condition_ids {
                Some(conditions) => conditions,
                None => self.state.storage.active_conditions(now, cutoff).await?,
            };
            let sequence = self.state.storage.last_sequence().await?;
            let mut response = Vec::with_capacity(conditions.len());
            for condition in conditions {
                let orders = self
                    .state
                    .storage
                    .live_orders(condition, now, self.state.quotes.max_live_orders() + 1)
                    .await?;
                let (bid, ask) = summaries::quotes(&orders);
                let mut trades = summaries::Trades::new(cutoff);
                self.state
                    .storage
                    .scan_confirmed(condition, None, |timestamp, record| {
                        trades.push(Fill::from_record(timestamp, &record))
                    })
                    .await?;
                let trades = trades.finish();
                response.push(Summary {
                    ask,
                    bid,
                    condition_id: condition,
                    last: trades.last,
                    previous: trades.previous,
                    trend: trades.trend,
                    volume24h: trades.volume,
                });
            }
            Ok(GetSummariesResponse { sequence, summaries: response, timestamp: now })
        })
        .await
    }

    /// List settlements by party, condition, order, status, and trade id with an exclusive
    /// sequence cursor.
    #[tracing::instrument(
        skip_all,
        fields(
            condition = ?parameters.condition_id.map(|condition| condition.0),
            account = ?parameters.account,
            order = ?parameters.hash,
            id = ?parameters.id,
            status = ?parameters.status,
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
            id: parameters.id,
            statuses: parameters.status.map(settlement_statuses),
        };
        self.bounded(&self.state.read_slots, async {
            Ok(self.state.storage.list_settlements(&filter, &page).await?)
        })
        .await
    }

    /// The maker a request's `authorization` proves, if it carries one: signed by the
    /// maker (EOA or ERC-1271 at the latest block) over a timestamp within
    /// [`MAX_TIMESTAMP_LEAD`] seconds of the server clock, either side. A stale or
    /// unverifiable authorization is refused, not ignored.
    pub(crate) async fn viewer(
        &self,
        authorization: Option<&Authorization>,
    ) -> Result<Option<Address>, BookError> {
        let Some(authorization) = authorization else { return Ok(None) };
        if Self::now().abs_diff(authorization.timestamp) > MAX_TIMESTAMP_LEAD {
            return Err(BookError::invalid(format!(
                "authorization timestamp is more than {MAX_TIMESTAMP_LEAD} seconds from the server clock"
            )));
        }
        let block = self.snapshot().await?;
        match self.state.chain.verify_cancel(&CancelRequest::Authorize(authorization), block).await
        {
            Ok(()) => Ok(Some(authorization.maker)),
            Err(CancelError::BadSignature) => {
                Err(BookError::invalid("authorization is not signed by the maker"))
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use book_core::Engine;
    use book_types::{ConditionId, Order, RestingOrder, Side};

    use super::*;

    /// An order of `shares` base units at `price` per share, on outcome 0 of `condition`.
    fn resting(condition: ConditionId, side: Side, shares: U256, price: U256) -> RestingOrder {
        let collateral = shares * price / U256::from(SHARE);
        let (maker_amount, taker_amount) = match side {
            Side::Buy => (collateral, shares),
            Side::Sell => (shares, collateral),
        };
        RestingOrder {
            order: Order {
                id: alloy::primitives::B256::repeat_byte(1),
                maker: Address::repeat_byte(2),
                token_id: U256::from_be_slice(condition.0.as_slice()) << 8,
                side,
                maker_amount,
                taker_amount,
            },
            remaining: maker_amount,
        }
    }

    #[test]
    fn reported_limits_are_the_bounds_the_engine_enforces() {
        let condition = ConditionId(alloy::primitives::FixedBytes::repeat_byte(0x01));
        let limits = limits();
        let accepts = |side, shares, price| {
            Engine::new(condition.as_engine_id())
                .and_then(|mut engine| engine.rest(resting(condition, side, shares, price)))
                .is_ok()
        };
        let one = U256::from(1);
        for side in [Side::Buy, Side::Sell] {
            assert!(accepts(side, limits.min_shares, limits.min_price), "{side:?}");
            assert!(accepts(side, limits.min_shares, limits.max_price), "{side:?}");
            assert!(!accepts(side, limits.min_shares, limits.min_price - one), "{side:?}");
            assert!(!accepts(side, limits.min_shares, limits.max_price + one), "{side:?}");
            assert!(!accepts(side, limits.min_shares - one, limits.min_price), "{side:?}");
            assert!(!accepts(side, U256::ZERO, limits.min_price), "{side:?}");
        }
        assert_eq!(limits.min_shares * limits.min_price / U256::from(SHARE), limits.min_collateral);
        assert_eq!(limits.max_live_orders, None);
    }
}
