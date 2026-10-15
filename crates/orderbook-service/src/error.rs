//! JSON-RPC error mapping, following Relay's per-domain `From<Error> for ErrorObject`.

use jsonrpsee::types::{
    ErrorObjectOwned,
    error::{INTERNAL_ERROR_CODE, INVALID_PARAMS_CODE},
};

use crate::{
    BackstopError, BookError, QuoteError,
    exchange::ExchangeError,
    storage::{SettlementConflict, StorageError},
    types::rpc::{CAPACITY_CODE, NOT_FOUND_CODE, Rejection, UNAVAILABLE_CODE},
};

impl From<BookError> for ErrorObjectOwned {
    fn from(error: BookError) -> Self {
        match error {
            BookError::Rejected(rejection, message) => rejection.into_rpc_error(message),
            BookError::NotFound => {
                ErrorObjectOwned::owned(NOT_FOUND_CODE, "order not found", None::<()>)
            }
            BookError::Capacity => {
                ErrorObjectOwned::owned(CAPACITY_CODE, "book request capacity reached", None::<()>)
            }
            BookError::ShuttingDown => {
                ErrorObjectOwned::owned(UNAVAILABLE_CODE, "service is shutting down", None::<()>)
            }
            BookError::Timeout => ErrorObjectOwned::owned(
                UNAVAILABLE_CODE,
                "request deadline exceeded; the order was not accepted unless it is listed",
                None::<()>,
            ),
            BookError::Paused => ErrorObjectOwned::owned(
                UNAVAILABLE_CODE,
                "Exchange is paused; resubmit when trading resumes",
                None::<()>,
            ),
            BookError::Quote(QuoteError::InvalidInput(message)) => {
                ErrorObjectOwned::owned(INVALID_PARAMS_CODE, message, None::<()>)
            }
            BookError::Quote(QuoteError::Capacity) => {
                ErrorObjectOwned::owned(CAPACITY_CODE, "matching capacity reached", None::<()>)
            }
            BookError::Quote(QuoteError::ShuttingDown) => {
                ErrorObjectOwned::owned(UNAVAILABLE_CODE, "service is shutting down", None::<()>)
            }
            BookError::Storage(StorageError::BookFull) => {
                Rejection::Invalid.into_rpc_error("condition has reached its live order limit")
            }
            // Conflict details describe operator state (other Exchanges, nonces, invariants)
            // and stay in the logs; clients see only the retry hint.
            BookError::Storage(StorageError::SettlementConflict(
                conflict @ (SettlementConflict::OrderUnavailable(_)
                | SettlementConflict::AssetReserved(_)
                | SettlementConflict::OrderNotReservable(_)),
            )) => {
                tracing::debug!(detail = conflict.detail(), "Settlement conflict");
                Rejection::Unfillable.into_rpc_error(conflict.to_string())
            }
            BookError::Storage(StorageError::SettlementConflict(
                conflict @ SettlementConflict::OperatorBusy(_),
            )) => {
                tracing::debug!(detail = conflict.detail(), "Settlement conflict");
                Rejection::Pending.into_rpc_error(conflict.to_string())
            }
            BookError::Storage(StorageError::SettlementConflict(conflict)) => {
                tracing::error!(
                    detail = conflict.detail(),
                    conflict = ?conflict,
                    "Settlement conflict violated an invariant"
                );
                ErrorObjectOwned::owned(INTERNAL_ERROR_CODE, "internal error", None::<()>)
            }
            BookError::Exchange(ExchangeError::Quote(QuoteError::InvalidInput(message))) => {
                ErrorObjectOwned::owned(INVALID_PARAMS_CODE, message, None::<()>)
            }
            // The book converts this to a structured `invalid` rejection before it gets
            // here; the mapping stays so no path can report a client error as internal.
            BookError::Backstop(BackstopError::Slippage { .. }) => Rejection::Invalid
                .into_rpc_error("backstop slippage exceeds the pool policy maximum"),
            BookError::WrongChain
            | BookError::Startup(_)
            | BookError::Operator(_)
            | BookError::Storage(_)
            | BookError::Exchange(_)
            | BookError::Quote(_)
            | BookError::Cancel(_)
            | BookError::Transport(_)
            | BookError::Backstop(_) => {
                tracing::error!(error = %error, "Book request failed");
                ErrorObjectOwned::owned(INTERNAL_ERROR_CODE, "internal error", None::<()>)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use book_core::Error;

    use super::*;

    #[test]
    fn internal_failures_are_not_client_errors_and_do_not_leak_details() {
        for error in [Error::Arithmetic, Error::Matching("private dependency detail".into())] {
            let response: ErrorObjectOwned = BookError::Quote(error.into()).into();
            assert_eq!(response.code(), INTERNAL_ERROR_CODE);
            assert_eq!(response.message(), "internal error");
            assert!(response.data().is_none());
        }
        for error in
            [Error::InvalidOrder("bad amount"), Error::WrongCondition, Error::DuplicateOrder]
        {
            let response: ErrorObjectOwned = BookError::Quote(error.into()).into();
            assert_eq!(response.code(), INVALID_PARAMS_CODE);
        }
    }

    #[test]
    fn rejections_carry_structured_data_and_better_infra_codes() {
        let response: ErrorObjectOwned =
            BookError::Rejected(Rejection::Pending, "a settlement is pending".into()).into();
        assert_eq!(response.code(), -32002);
        assert_eq!(response.data().map(|data| data.get()), Some(r#"{"rejection":"pending"}"#));
        let response: ErrorObjectOwned = BookError::NotFound.into();
        assert_eq!(response.code(), NOT_FOUND_CODE);
    }

    #[test]
    fn backstop_slippage_is_invalid_and_other_backstop_failures_are_internal() {
        let response: ErrorObjectOwned =
            BookError::Backstop(BackstopError::Slippage { requested: 500, max: 100 }).into();
        assert_eq!(response.code(), INVALID_PARAMS_CODE);
        assert_eq!(response.message(), "backstop slippage exceeds the pool policy maximum");
        assert_eq!(response.data().map(|data| data.get()), Some(r#"{"rejection":"invalid"}"#));
        for error in [
            BackstopError::Key("cannot read the signer key file"),
            BackstopError::UnknownBlock(Default::default()),
        ] {
            let response: ErrorObjectOwned = BookError::Backstop(error).into();
            assert_eq!(response.code(), INTERNAL_ERROR_CODE);
            assert_eq!(response.message(), "internal error");
            assert!(response.data().is_none());
        }
    }

    #[test]
    fn settlement_conflicts_map_to_rejections_without_internal_detail() {
        let detail = "operator has a pending transaction for another Exchange";
        for conflict in [
            SettlementConflict::OrderUnavailable(detail),
            SettlementConflict::AssetReserved(detail),
            SettlementConflict::OrderNotReservable(detail),
        ] {
            let response: ErrorObjectOwned =
                BookError::Storage(StorageError::SettlementConflict(conflict)).into();
            assert_eq!(response.code(), Rejection::Unfillable.code(), "{conflict:?}");
            assert_eq!(response.message(), "liquidity changed; resubmit");
            assert_eq!(
                response.data().map(|data| data.get()),
                Some(r#"{"rejection":"unfillable"}"#)
            );
        }
        let response: ErrorObjectOwned = BookError::Storage(StorageError::SettlementConflict(
            SettlementConflict::OperatorBusy(detail),
        ))
        .into();
        assert_eq!(response.code(), Rejection::Pending.code());
        assert!(!response.message().contains("Exchange"));
        assert_eq!(response.data().map(|data| data.get()), Some(r#"{"rejection":"pending"}"#));
        for conflict in
            [SettlementConflict::PlanMismatch(detail), SettlementConflict::Internal(detail)]
        {
            let response: ErrorObjectOwned =
                BookError::Storage(StorageError::SettlementConflict(conflict)).into();
            assert_eq!(response.code(), INTERNAL_ERROR_CODE, "{conflict:?}");
            assert_eq!(response.message(), "internal error");
            assert!(response.data().is_none());
        }
    }
}
