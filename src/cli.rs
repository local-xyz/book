use std::{net::SocketAddr, time::Duration};

use book_service::{
    AdmissionConfig, BackstopConfig, Config, SettlementConfig, types::rpc::Contracts,
};
use clap::{Parser, ValueEnum};

/// Log line encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogFormat {
    /// Human-readable lines.
    #[default]
    Text,
    /// One JSON object per line, with span fields flattened in.
    Json,
}

/// Process-level settings that do not belong to the service [`Config`].
#[derive(Clone, Debug)]
pub(crate) struct Process {
    /// Log line encoding.
    pub(crate) log_format: LogFormat,
    /// Prometheus scrape listener, if metrics are exported.
    pub(crate) metrics_address: Option<SocketAddr>,
}

/// Prediction market order book service.
#[derive(Debug, Parser)]
#[command(name = "book", version, about)]
pub(crate) struct Cli {
    /// PostgreSQL URL for the durable order and settlement ledger.
    #[arg(long, env = "ORDERBOOK_DATABASE_URL")]
    database_url: String,
    /// Ethereum HTTP RPC endpoint used to validate orders and submit settlements.
    #[arg(long, env = "ORDERBOOK_RPC_URL")]
    rpc_url: url::Url,
    /// Expected Ethereum chain ID.
    #[arg(long, env = "ORDERBOOK_CHAIN_ID")]
    chain_id: u64,
    /// Exchange proxy address.
    #[arg(long, env = "ORDERBOOK_EXCHANGE")]
    exchange: alloy_primitives::Address,
    /// The market stack as a JSON object with the nine camelCase keys of
    /// `orderbook_getCapabilities` `contracts`; its `exchange` must equal `--exchange`.
    #[arg(long, env = "ORDERBOOK_CONTRACTS", value_parser = parse_contracts)]
    contracts: Contracts,
    /// File containing the dedicated operator private key.
    #[arg(long, env = "ORDERBOOK_OPERATOR_KEY_FILE")]
    operator_key_file: std::path::PathBuf,
    /// Maximum simultaneous admission or cancellation requests.
    #[arg(long, default_value_t = 4)]
    max_concurrent_book_requests: u32,
    /// Maximum simultaneous book reads (order, trade, book, and health lookups).
    #[arg(long, default_value_t = 32, value_parser = clap::value_parser!(u32).range(1..=1024))]
    max_concurrent_book_reads: u32,
    /// Maximum seconds for one complete book request.
    #[arg(long, default_value_t = 15)]
    book_request_timeout_secs: u64,
    /// PostgreSQL pool size. Defaults to the request and read limits plus two.
    #[arg(long)]
    database_pool_size: Option<u32>,
    /// Seconds between settlement recovery passes.
    #[arg(long, default_value_t = 1)]
    settlement_poll_interval_secs: u64,
    /// Maximum settlements without a receipt at once (consecutive nonces). 1 serializes them.
    #[arg(
        long,
        env = "ORDERBOOK_MAX_UNMINED_SETTLEMENTS",
        default_value_t = 4,
        value_parser = clap::value_parser!(u32).range(1..=64)
    )]
    max_unmined_settlements: u32,
    /// Seconds a settlement may stay without a receipt before its envelope is fee-bumped.
    /// Must be at least the poll interval.
    #[arg(long, default_value_t = 30)]
    settlement_stuck_after_secs: u64,
    /// Maximum fee-bumped replacement envelopes per settlement.
    #[arg(long, default_value_t = 8)]
    max_fee_bumps: u32,
    /// Ceiling for a replacement envelope's maxFeePerGas, in gwei.
    #[arg(long, default_value_t = 1_000, value_parser = clap::value_parser!(u64).range(1..))]
    max_fee_per_gas_gwei: u64,
    /// Consecutive recovery passes a mined settlement's receipt must be missing before it
    /// is treated as reorged out and rebroadcast. 1 disables the hysteresis.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    max_receipt_misses: u32,

    /// HTTP listen address.
    #[arg(long, env = "ORDERBOOK_LISTEN_ADDRESS", default_value = "127.0.0.1:8548")]
    listen_address: SocketAddr,
    /// Serve Prometheus metrics at this address (`GET /metrics`). Disabled when unset.
    #[arg(long, env = "ORDERBOOK_METRICS_ADDRESS")]
    metrics_address: Option<SocketAddr>,
    /// Log line encoding. Verbosity comes from `RUST_LOG` (default `info`).
    #[arg(long, env = "ORDERBOOK_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,
    /// Maximum live orders stored per condition (1 to 10000); a fuller condition refuses new
    /// orders. `--max-makers` is a deprecated alias.
    #[arg(
        long,
        alias = "max-makers",
        default_value_t = 1000,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=10_000)
    )]
    max_live_orders: usize,
    /// Maximum makers one settlement may include (1 to 100). A crossing taker is filled by
    /// the best-priced earliest makers up to this count; its remainder rests or is cancelled.
    #[arg(
        long,
        default_value_t = 20,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=100)
    )]
    max_makers_per_match: usize,
    /// Let one balance back several resting orders: admission subtracts only the asset
    /// reserved by unresolved trades, not the maker's other live orders in the same asset.
    #[arg(long, env = "ORDERBOOK_ALLOW_OVERCOMMITMENT")]
    allow_overcommitment: bool,
    /// Maximum simultaneous matching jobs.
    #[arg(long, default_value_t = 4)]
    max_concurrent_quotes: u32,
    /// Maximum seconds to wait for accepted work during shutdown.
    #[arg(long, default_value_t = 10)]
    shutdown_timeout_secs: u64,

    /// TradingPolicy address that signs LMSR backstop permits. Enables the backstop together
    /// with at least one `--backstop-pool` and `--backstop-signer-key-file`.
    #[arg(
        long,
        env = "ORDERBOOK_BACKSTOP_POLICY",
        requires = "backstop_pool",
        requires = "backstop_signer_key_file"
    )]
    backstop_policy: Option<alloy_primitives::Address>,
    /// Managed BinaryLmsr pool admitted by the policy; repeat for each pool (one per binary
    /// condition). Verified against the policy at startup.
    #[arg(
        long,
        env = "ORDERBOOK_BACKSTOP_POOLS",
        value_delimiter = ',',
        requires = "backstop_policy",
        requires = "backstop_signer_key_file"
    )]
    backstop_pool: Vec<alloy_primitives::Address>,
    /// File containing the policy signer private key. Must differ from the operator key.
    #[arg(
        long,
        env = "ORDERBOOK_BACKSTOP_SIGNER_KEY_FILE",
        requires = "backstop_policy",
        requires = "backstop_pool"
    )]
    backstop_signer_key_file: Option<std::path::PathBuf>,
    /// Backstop permit lifetime in seconds (1 to 60), clamped to each pool's policy maximum.
    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(1..=60),
        requires = "backstop_policy"
    )]
    backstop_lifetime_secs: u64,
}

fn parse_contracts(value: &str) -> Result<Contracts, String> {
    serde_json::from_str(value).map_err(|error| format!("invalid contracts JSON: {error}"))
}

impl Cli {
    /// Process-level settings, read before the rest is converted into a [`Config`].
    pub(crate) fn process(&self) -> Process {
        Process { log_format: self.log_format, metrics_address: self.metrics_address }
    }
}

impl From<Cli> for Config {
    fn from(cli: Cli) -> Self {
        let admission = AdmissionConfig {
            settlement: SettlementConfig {
                poll_interval: Duration::from_secs(cli.settlement_poll_interval_secs),
                max_unmined: cli.max_unmined_settlements,
                stuck_after: Duration::from_secs(cli.settlement_stuck_after_secs),
                max_fee_bumps: cli.max_fee_bumps,
                max_fee_per_gas: u128::from(cli.max_fee_per_gas_gwei) * 1_000_000_000,
                max_receipt_misses: cli.max_receipt_misses,
                ..SettlementConfig::new(cli.operator_key_file)
            },
            database_url: cli.database_url,
            rpc_url: cli.rpc_url,
            chain_id: cli.chain_id,
            exchange: cli.exchange,
            contracts: cli.contracts,
            max_concurrent_requests: cli.max_concurrent_book_requests,
            request_timeout: Duration::from_secs(cli.book_request_timeout_secs),
            pool_size: cli.database_pool_size,
        };
        // Clap's `requires` makes the three required flags all-or-nothing; the lifetime
        // always has a default and is only meaningful with them.
        let backstop = match (cli.backstop_policy, cli.backstop_signer_key_file) {
            (Some(policy), Some(signer_key_file)) => Some(BackstopConfig {
                lifetime: Duration::from_secs(cli.backstop_lifetime_secs),
                ..BackstopConfig::new(policy, cli.backstop_pool, signer_key_file)
            }),
            _ => None,
        };
        Self {
            backstop,
            listen_address: cli.listen_address,
            max_live_orders: cli.max_live_orders,
            max_makers_per_match: cli.max_makers_per_match,
            strict_funding: !cli.allow_overcommitment,
            max_concurrent_quotes: cli.max_concurrent_quotes,
            max_concurrent_reads: cli.max_concurrent_book_reads,
            shutdown_timeout: Duration::from_secs(cli.shutdown_timeout_secs),
            ..Self::new(admission)
        }
    }
}
