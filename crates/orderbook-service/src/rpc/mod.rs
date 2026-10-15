//! Order book RPC interface.
//!
//! [`OrderBookApiServer`] and [`OrderBookApiClient`] describe the Better Infra protocol
//! served by [`crate::OrderBookService`].

mod orderbook;
pub use orderbook::*;
