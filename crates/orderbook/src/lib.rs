//! Prediction market matching with a deterministic price-time ladder.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod engine;
pub use engine::Engine;

mod error;
pub use error::Error;
