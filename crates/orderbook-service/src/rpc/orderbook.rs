use alloy::primitives::Address;
use jsonrpsee::{
    core::{RpcResult, async_trait},
    proc_macros::rpc,
};

use crate::{
    BookService,
    storage::{SettlementRecord, SettlementStatus, StoredOrder},
    types::rpc::{
        CancelAllParameters, CancelAllResponse, CancelMarketParameters, CancelMarketResponse,
        CancelOrdersParameters, CancelOrdersResponse, CancelResponse, EntryOrder,
        GetBookParameters, GetBookResponse, GetCandlesParameters, GetCandlesResponse,
        GetCapabilitiesResponse, GetOrderParameters, GetOrderResponse, GetOrdersParameters,
        GetOrdersResponse, GetSummariesParameters, GetSummariesResponse, GetTradesParameters,
        GetTradesResponse, Health, MakerParty, NotCancelled, OrderEntry, SubmitOrderParameters,
        SubmitOrderResponse, Trade, TradeParty, TradeSettlement, TradeStatus,
    },
};

/// Better Infra order book protocol, using Relay's typed server/client trait pattern.
#[rpc(server, client, namespace = "orderbook")]
pub trait OrderBookApi {
    /// Accept a signed order under its execution policy and commit any crossing trades.
    /// Returned trades are `pending`: signed and durably reserved, not yet on chain. A `fak`
    /// order with `backstop` may also return a signed LMSR pool permit for its residual. The
    /// entry carries its signature: the submitter holds it already.
    #[method(name = "submitOrder")]
    async fn submit_order(
        &self,
        parameters: SubmitOrderParameters,
    ) -> RpcResult<SubmitOrderResponse>;

    /// Read an accepted order; an unknown hash returns the resource-not-found error. The
    /// signature is included only for the maker its `authorization` proves.
    #[method(name = "getOrder")]
    async fn get_order(&self, parameters: GetOrderParameters) -> RpcResult<GetOrderResponse>;

    /// List orders using filters and an exclusive sequence cursor. Signatures are included
    /// only on the orders of the maker its `authorization` proves.
    #[method(name = "getOrders")]
    async fn get_orders(&self, parameters: GetOrdersParameters) -> RpcResult<GetOrdersResponse>;

    /// List trades with their settlement status using filters and an exclusive sequence cursor.
    #[method(name = "getTrades")]
    async fn get_trades(&self, parameters: GetTradesParameters) -> RpcResult<GetTradesResponse>;

    /// Read price levels for live orders placed on each outcome, plus the backstop pool's
    /// one-share marginals and reserves when one is registered for the condition.
    #[method(name = "getBook")]
    async fn get_book(&self, parameters: GetBookParameters) -> RpcResult<GetBookResponse>;

    /// Read candles over a condition's confirmed trades, oldest first.
    #[method(name = "getCandles")]
    async fn get_candles(&self, parameters: GetCandlesParameters) -> RpcResult<GetCandlesResponse>;

    /// Read per-condition market summaries on the YES axis over the trailing 24h window:
    /// best folded quotes, the last and window-opening trade prices, taker volume, and
    /// hourly closes. One request answers a whole catalogue view.
    #[method(name = "getSummaries")]
    async fn get_summaries(
        &self,
        parameters: GetSummariesParameters,
    ) -> RpcResult<GetSummariesResponse>;

    /// Cancel named orders with a maker-signed request.
    #[method(name = "cancelOrders")]
    async fn cancel_orders(
        &self,
        parameters: CancelOrdersParameters,
    ) -> RpcResult<CancelOrdersResponse>;

    /// Cancel a maker's live orders in a condition accepted at or before the signed cutoff.
    #[method(name = "cancelMarket")]
    async fn cancel_market(
        &self,
        parameters: CancelMarketParameters,
    ) -> RpcResult<CancelMarketResponse>;

    /// Cancel a maker's live orders accepted at or before the signed cutoff.
    #[method(name = "cancelAll")]
    async fn cancel_all(&self, parameters: CancelAllParameters) -> RpcResult<CancelAllResponse>;

    /// Report the static configuration per served chain: the market stack, admission
    /// limits, settlement accounts, and backstop pools. `chain_ids` restricts the answer;
    /// absent means every served chain.
    #[method(name = "getCapabilities")]
    async fn get_capabilities(
        &self,
        chain_ids: Option<Vec<u64>>,
    ) -> RpcResult<GetCapabilitiesResponse>;

    /// Report what changes while the service runs: operator collateral, pool state, live
    /// orders, unresolved trades, the last sequence, and whether new orders are refused.
    #[method(name = "health")]
    async fn health(&self) -> RpcResult<Health>;
}

/// Server implementation over the durable book service.
#[derive(Clone, Debug)]
pub(crate) struct OrderBookRpc {
    book: BookService,
}

impl OrderBookRpc {
    pub(crate) fn new(book: BookService) -> Self {
        Self { book }
    }
}

#[async_trait]
impl OrderBookApiServer for OrderBookRpc {
    async fn submit_order(
        &self,
        parameters: SubmitOrderParameters,
    ) -> RpcResult<SubmitOrderResponse> {
        let submission = self.book.submit(parameters).await?;
        let now = BookService::now();
        let maker = Some(submission.stored.record.order.maker);
        Ok(SubmitOrderResponse {
            entry: entry(&submission.stored, now, maker),
            trades: submission.settlements.iter().map(trade).collect(),
            backstop: submission.backstop.as_deref().map(|permit| permit.wire()),
        })
    }

    async fn get_order(&self, parameters: GetOrderParameters) -> RpcResult<GetOrderResponse> {
        let (stored, viewer) =
            self.book.get_order(parameters.hash, parameters.authorization.as_ref()).await?;
        Ok(entry(&stored, BookService::now(), viewer))
    }

    async fn get_orders(&self, parameters: GetOrdersParameters) -> RpcResult<GetOrdersResponse> {
        let (orders, viewer) = self.book.list_orders(parameters).await?;
        let now = BookService::now();
        Ok(orders.iter().map(|stored| entry(stored, now, viewer)).collect())
    }

    async fn get_trades(&self, parameters: GetTradesParameters) -> RpcResult<GetTradesResponse> {
        Ok(self.book.list_trades(parameters).await?.iter().map(trade).collect())
    }

    async fn get_book(&self, parameters: GetBookParameters) -> RpcResult<GetBookResponse> {
        Ok(self.book.depth(parameters.condition_id).await?)
    }

    async fn get_candles(&self, parameters: GetCandlesParameters) -> RpcResult<GetCandlesResponse> {
        Ok(self.book.candles(parameters).await?)
    }

    async fn get_summaries(
        &self,
        parameters: GetSummariesParameters,
    ) -> RpcResult<GetSummariesResponse> {
        Ok(self.book.summaries(parameters).await?)
    }

    async fn cancel_orders(
        &self,
        parameters: CancelOrdersParameters,
    ) -> RpcResult<CancelOrdersResponse> {
        let maker = parameters.cancel.maker;
        let (cancelled, not_cancelled) = self.book.cancel_orders(parameters.cancel).await?;
        Ok(cancel_response(&cancelled, not_cancelled, maker))
    }

    async fn cancel_market(
        &self,
        parameters: CancelMarketParameters,
    ) -> RpcResult<CancelMarketResponse> {
        let maker = parameters.cancel.cancel.maker;
        let cancelled = self.book.cancel_market(parameters.cancel).await?;
        Ok(cancel_response(&cancelled, Vec::new(), maker))
    }

    async fn cancel_all(&self, parameters: CancelAllParameters) -> RpcResult<CancelAllResponse> {
        let maker = parameters.cancel.maker;
        let cancelled = self.book.cancel_all(parameters.cancel).await?;
        Ok(cancel_response(&cancelled, Vec::new(), maker))
    }

    async fn get_capabilities(
        &self,
        chain_ids: Option<Vec<u64>>,
    ) -> RpcResult<GetCapabilitiesResponse> {
        Ok(self.book.capabilities(chain_ids.as_deref()))
    }

    async fn health(&self) -> RpcResult<Health> {
        Ok(self.book.health().await?)
    }
}

/// The cancelled entries are the signing maker's own, so they carry their signatures.
fn cancel_response(
    cancelled: &[StoredOrder],
    not_cancelled: Vec<NotCancelled>,
    maker: Address,
) -> CancelResponse {
    let now = BookService::now();
    CancelResponse {
        cancelled: cancelled.iter().map(|stored| entry(stored, now, Some(maker))).collect(),
        not_cancelled,
    }
}

/// Public projection of a stored order at the operator's current clock, as `viewer` (the
/// maker a request proved, if any) sees it: the signature only for the order's maker.
pub(crate) fn entry(stored: &StoredOrder, now: u64, viewer: Option<Address>) -> OrderEntry {
    let order = &stored.record.order;
    OrderEntry {
        expiration: stored.record.expiration,
        hash: stored.record.id,
        order: if viewer == Some(order.maker) {
            EntryOrder::signed(order)
        } else {
            EntryOrder::redacted(order)
        },
        order_type: stored.record.order_type,
        received_at: stored.record.received_at,
        remaining: stored.remaining(),
        reserved: stored.pending_amount,
        sequence: stored.sequence_u64(),
        status: stored.status_at(now),
    }
}

/// Why a settlement whose finalized receipt reverted is `failed`.
pub const REVERTED: &str = "settlement transaction reverted on chain";
/// Why a settlement whose nonce another transaction consumed is `failed`.
pub const ABANDONED: &str = "settlement nonce was consumed by another transaction";

/// Internal settlement states each wire status covers; the inverse of [`trade_settlement`].
pub(crate) fn settlement_statuses(status: TradeStatus) -> &'static [SettlementStatus] {
    match status {
        TradeStatus::Pending => &[SettlementStatus::Pending],
        TradeStatus::Submitted => &[SettlementStatus::Retrying, SettlementStatus::Mined],
        TradeStatus::Confirmed => &[SettlementStatus::Confirmed],
        TradeStatus::Failed => &[SettlementStatus::Reverted],
    }
}

/// Wire status of a settlement and the fields it carries. A committed plan whose original
/// envelope has no receipt is `pending`; a fee-bumped or mined but unfinalized one is
/// `submitted`. The `bundleId` is the settlement's transaction hash (see
/// [`TradeSettlement`]): the current envelope's until a receipt is finalized.
pub(crate) fn trade_settlement(record: &SettlementRecord) -> TradeSettlement {
    let bundle_id = format!("{:#x}", record.transaction_hash);
    match record.status {
        SettlementStatus::Pending => TradeSettlement::Pending {},
        SettlementStatus::Retrying | SettlementStatus::Mined => {
            TradeSettlement::Submitted { bundle_id }
        }
        SettlementStatus::Confirmed => TradeSettlement::Confirmed {
            bundle_id: Some(bundle_id),
            timestamp: record.confirmed_at.unwrap_or(record.committed_at),
            transaction_hash: Some(record.transaction_hash),
        },
        SettlementStatus::Reverted => match record.receipt {
            Some(_) => {
                TradeSettlement::Failed { bundle_id: Some(bundle_id), reason: REVERTED.into() }
            }
            None => TradeSettlement::Failed { bundle_id: None, reason: ABANDONED.into() },
        },
    }
}

/// Public projection of a durable settlement.
pub(crate) fn trade(record: &SettlementRecord) -> Trade {
    Trade {
        backstop: None,
        condition_id: record.condition(),
        id: record.trade_id(),
        makers: record
            .plan
            .makers
            .iter()
            .map(|fill| MakerParty {
                party: TradeParty {
                    address: fill.maker,
                    amount: fill.maker_fill_amount,
                    hash: fill.order_id,
                },
                kind: fill.kind,
            })
            .collect(),
        sequence: record.sequence_u64(),
        settler: record.operator,
        taker: TradeParty {
            address: record.plan.taker.order.maker,
            amount: record.plan.taker_fill_amount,
            hash: record.plan.taker.order.id,
        },
        settlement: trade_settlement(record),
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{B256, U256};
    use book_types::{MakerFill, MatchKind, Order, Plan, RestingOrder, Side};

    use super::*;
    use crate::storage::SettlementReceipt;

    const HASH: B256 = B256::repeat_byte(0xab);

    fn record(status: SettlementStatus) -> SettlementRecord {
        let maker = |byte: u8, amount: u64| MakerFill {
            order_id: B256::repeat_byte(byte),
            maker: Address::repeat_byte(byte),
            kind: MatchKind::Complementary,
            maker_fill_amount: U256::from(amount),
            maker_fee_amount: U256::ZERO,
        };
        SettlementRecord {
            sequence: 42,
            transaction_hash: HASH,
            operator: Address::repeat_byte(0x0a),
            nonce: 0,
            attempt: 0,
            fees: Default::default(),
            plan: Plan {
                taker: RestingOrder {
                    order: Order {
                        id: B256::repeat_byte(0x11),
                        maker: Address::repeat_byte(0x11),
                        token_id: U256::from(1u64 << 8),
                        side: Side::Buy,
                        maker_amount: U256::from(5_000_000),
                        taker_amount: U256::from(10_000_000),
                    },
                    remaining: U256::ZERO,
                },
                makers: vec![maker(0x22, 5_000_000), maker(0x33, 7)],
                taker_fill_amount: U256::from(2_500_000),
                taker_receive_amount: U256::from(5_000_007),
                taker_fee_amount: U256::ZERO,
            },
            status,
            committed_at: 100,
            mined: None,
            receipt_misses: 0,
            receipt: None,
            confirmed_at: None,
            raw_transaction: Default::default(),
        }
    }

    #[test]
    fn trade_id_matches_the_ts_proposal_id() {
        // `proposalId` in packages/book/src/Engine.ts, computed with ox for this record.
        assert_eq!(
            record(SettlementStatus::Pending).trade_id(),
            "0x5cbfcccecc555c99694b3b8b322e0b07888b1466cd75df2356dcea4ff0856bd5"
                .parse::<B256>()
                .unwrap()
        );
    }

    #[test]
    fn settlement_statuses_project_to_the_trade_union() {
        let bundle_id = format!("0x{}", "ab".repeat(32));
        assert_eq!(
            trade_settlement(&record(SettlementStatus::Pending)),
            TradeSettlement::Pending {}
        );
        for status in [SettlementStatus::Retrying, SettlementStatus::Mined] {
            assert_eq!(
                trade_settlement(&record(status)),
                TradeSettlement::Submitted { bundle_id: bundle_id.clone() }
            );
        }
        let mut confirmed = record(SettlementStatus::Confirmed);
        // Rows finalized before `confirmed_at` was recorded report their commit time.
        assert_eq!(
            trade_settlement(&confirmed),
            TradeSettlement::Confirmed {
                bundle_id: Some(bundle_id.clone()),
                timestamp: 100,
                transaction_hash: Some(HASH),
            }
        );
        confirmed.confirmed_at = Some(160);
        assert!(matches!(
            trade_settlement(&confirmed),
            TradeSettlement::Confirmed { timestamp: 160, .. }
        ));
        let mut reverted = record(SettlementStatus::Reverted);
        assert_eq!(
            trade_settlement(&reverted),
            TradeSettlement::Failed { bundle_id: None, reason: ABANDONED.into() }
        );
        reverted.receipt =
            Some(SettlementReceipt { success: false, block_number: 7, block_hash: B256::ZERO });
        assert_eq!(
            trade_settlement(&reverted),
            TradeSettlement::Failed { bundle_id: Some(bundle_id), reason: REVERTED.into() }
        );
        // Every internal state is reported under exactly the wire status that selects it.
        for status in [
            SettlementStatus::Pending,
            SettlementStatus::Retrying,
            SettlementStatus::Mined,
            SettlementStatus::Confirmed,
            SettlementStatus::Reverted,
        ] {
            let wire = trade_settlement(&record(status)).status();
            for candidate in [
                TradeStatus::Pending,
                TradeStatus::Submitted,
                TradeStatus::Confirmed,
                TradeStatus::Failed,
            ] {
                assert_eq!(
                    settlement_statuses(candidate).contains(&status),
                    candidate == wire,
                    "{status:?} {candidate:?}"
                );
            }
        }
    }

    #[test]
    fn trades_serialize_with_exactly_their_status_fields() {
        let keys = |status| {
            let value = serde_json::to_value(trade(&record(status))).unwrap();
            let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            (value["status"].as_str().unwrap().to_owned(), keys.join(","))
        };
        let base = "conditionId,id,makers,sequence,settler,status,taker";
        assert_eq!(keys(SettlementStatus::Pending), ("pending".into(), base.into()));
        assert_eq!(keys(SettlementStatus::Mined), ("submitted".into(), format!("bundleId,{base}")));
        assert_eq!(
            keys(SettlementStatus::Confirmed),
            ("confirmed".into(), format!("bundleId,{base},timestamp,transactionHash"))
        );
        assert_eq!(
            keys(SettlementStatus::Reverted),
            ("failed".into(), "conditionId,id,makers,reason,sequence,settler,status,taker".into())
        );
        let wire = trade(&record(SettlementStatus::Pending));
        assert_eq!(wire.settler, Address::repeat_byte(0x0a));
        assert_eq!(wire.makers[1].kind, MatchKind::Complementary);
        let round_trip: Trade =
            serde_json::from_value(serde_json::to_value(&wire).unwrap()).unwrap();
        assert_eq!(round_trip, wire);
    }
}
