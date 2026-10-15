//! Order book RPC service: signed-order admission, matching, and asynchronous settlement.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod config;
pub use config::{AdmissionConfig, BackstopConfig, Config, SettlementConfig};

pub mod backstop;
pub use backstop::{Backstop, BackstopError};

mod service;
pub use service::{Error, OrderBookService};

pub mod rpc;
pub mod types;

mod quote;
pub use quote::{QuoteError, QuoteMetrics, QuoteService};

pub mod exchange;

pub mod contracts;

mod book;
pub use book::{BookError, BookService, Dependencies};

pub mod chain;

mod error;

pub mod metrics;

pub mod storage;

pub mod operator;
pub use operator::{FeeCap, OperatorError};

mod cancel;
pub use cancel::{CancelError, CancelRequest};
