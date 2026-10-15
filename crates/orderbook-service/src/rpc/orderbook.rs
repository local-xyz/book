use jsonrpsee::{
    core::{RpcResult, async_trait},
    proc_macros::rpc,
};

use crate::{
    BookService,
    storage::{SettlementRecord, SettlementStatus, StoredOrder},
    types::rpc::{
        CancelAllParameters, CancelAllResponse, CancelMarketParameters, CancelMarketResponse,
        CancelOrdersParameters, CancelOrdersResponse, CancelResponse, Capabilities,
        GetBookParameters, GetBookResponse, GetOrderParameters, GetOrderResponse,
        GetOrdersParameters, GetOrdersResponse, GetTradesParameters, GetTradesResponse, MakerParty,
        NotCancelled, OrderEntry, SubmitOrderParameters, SubmitOrderResponse, Trade, TradeParty,
        TradeStatus,
    },
};

/// Better Infra order book protocol, using Relay's typed server/client trait pattern.
#[rpc(server, client, namespace = "orderbook")]
pub trait OrderBookApi {
    /// Accept a signed order under its execution policy and commit any crossing trades.
    /// Returned trades are `matched`: signed and durably reserved, not yet on chain. A `fak`
    /// order with `backstop` may also return a signed LMSR pool permit for its residual.
    #[method(name = "submitOrder")]
    async fn submit_order(
        &self,
        parameters: SubmitOrderParameters,
    ) -> RpcResult<SubmitOrderResponse>;

    /// Read an accepted order; an unknown hash returns the resource-not-found error.
    #[method(name = "getOrder")]
    async fn get_order(&self, parameters: GetOrderParameters) -> RpcResult<GetOrderResponse>;

    /// List orders using filters and an exclusive sequence cursor.
    #[method(name = "getOrders")]
    async fn get_orders(&self, parameters: GetOrdersParameters) -> RpcResult<GetOrdersResponse>;

    /// List trades with their settlement status using filters and an exclusive sequence cursor.
    #[method(name = "getTrades")]
    async fn get_trades(&self, parameters: GetTradesParameters) -> RpcResult<GetTradesResponse>;

    /// Read price levels for live orders placed on each outcome, plus the backstop pool's
    /// one-share marginals and reserves when one is registered for the condition.
    #[method(name = "getBook")]
    async fn get_book(&self, parameters: GetBookParameters) -> RpcResult<GetBookResponse>;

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

    /// Report chain, Exchange, operator, live order count, last event sequence, unresolved
    /// settlements, recovery worker status, backstop status, and readiness.
    #[method(name = "getCapabilities")]
    async fn get_capabilities(&self) -> RpcResult<Capabilities>;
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
        Ok(SubmitOrderResponse {
            entry: entry(&submission.stored, now),
            trades: submission.settlements.iter().map(trade).collect(),
            backstop: submission.backstop.as_deref().map(|permit| permit.wire()),
        })
    }

    async fn get_order(&self, parameters: GetOrderParameters) -> RpcResult<GetOrderResponse> {
        let stored = self.book.get_order(parameters.hash).await?;
        Ok(entry(&stored, BookService::now()))
    }

    async fn get_orders(&self, parameters: GetOrdersParameters) -> RpcResult<GetOrdersResponse> {
        let orders = self.book.list_orders(parameters).await?;
        let now = BookService::now();
        Ok(orders.iter().map(|stored| entry(stored, now)).collect())
    }

    async fn get_trades(&self, parameters: GetTradesParameters) -> RpcResult<GetTradesResponse> {
        Ok(self.book.list_trades(parameters).await?.iter().map(trade).collect())
    }

    async fn get_book(&self, parameters: GetBookParameters) -> RpcResult<GetBookResponse> {
        Ok(self.book.depth(parameters.condition_id).await?)
    }

    async fn cancel_orders(
        &self,
        parameters: CancelOrdersParameters,
    ) -> RpcResult<CancelOrdersResponse> {
        let (cancelled, not_cancelled) = self.book.cancel_orders(parameters.cancel).await?;
        Ok(cancel_response(&cancelled, not_cancelled))
    }

    async fn cancel_market(
        &self,
        parameters: CancelMarketParameters,
    ) -> RpcResult<CancelMarketResponse> {
        let cancelled = self.book.cancel_market(parameters.cancel).await?;
        Ok(cancel_response(&cancelled, Vec::new()))
    }

    async fn cancel_all(&self, parameters: CancelAllParameters) -> RpcResult<CancelAllResponse> {
        let cancelled = self.book.cancel_all(parameters.cancel).await?;
        Ok(cancel_response(&cancelled, Vec::new()))
    }

    async fn get_capabilities(&self) -> RpcResult<Capabilities> {
        Ok(self.book.get_capabilities().await?)
    }
}

fn cancel_response(cancelled: &[StoredOrder], not_cancelled: Vec<NotCancelled>) -> CancelResponse {
    let now = BookService::now();
    CancelResponse {
        cancelled: cancelled.iter().map(|stored| entry(stored, now)).collect(),
        not_cancelled,
    }
}

/// Public projection of a stored order at the operator's current clock.
pub(crate) fn entry(stored: &StoredOrder, now: u64) -> OrderEntry {
    OrderEntry {
        expiration: stored.record.expiration,
        hash: stored.record.id,
        order: stored.record.order.clone(),
        order_type: stored.record.order_type,
        received_at: stored.record.received_at,
        remaining: stored.remaining(),
        reserved: stored.pending_amount,
        sequence: stored.sequence_u64(),
        status: stored.status_at(now),
    }
}

/// Protocol view of a settlement state. A committed but unmined plan is `matched`; one
/// whose current envelope is a fee-bumped replacement is `retrying`.
fn trade_status(status: SettlementStatus) -> TradeStatus {
    match status {
        SettlementStatus::Pending => TradeStatus::Matched,
        SettlementStatus::Retrying => TradeStatus::Retrying,
        SettlementStatus::Mined => TradeStatus::Mined,
        SettlementStatus::Confirmed => TradeStatus::Confirmed,
        SettlementStatus::Reverted => TradeStatus::Failed,
    }
}

/// Public projection of a durable settlement. `transaction_hash` is the current envelope
/// and may change on a fee bump until the trade is `confirmed` or `failed`.
pub(crate) fn trade(record: &SettlementRecord) -> Trade {
    Trade {
        attempt: record.attempt,
        condition_id: record.condition(),
        confirmed_at: record.confirmed_at,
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
        status: trade_status(record.status),
        taker: TradeParty {
            address: record.plan.taker.order.maker,
            amount: record.plan.taker_fill_amount,
            hash: record.plan.taker.order.id,
        },
        timestamp: record.committed_at,
        transaction_hash: record.transaction_hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settlement_statuses_project_to_trade_statuses() {
        assert_eq!(trade_status(SettlementStatus::Pending), TradeStatus::Matched);
        assert_eq!(trade_status(SettlementStatus::Retrying), TradeStatus::Retrying);
        assert_eq!(trade_status(SettlementStatus::Mined), TradeStatus::Mined);
        assert_eq!(trade_status(SettlementStatus::Confirmed), TradeStatus::Confirmed);
        assert_eq!(trade_status(SettlementStatus::Reverted), TradeStatus::Failed);
    }
}
