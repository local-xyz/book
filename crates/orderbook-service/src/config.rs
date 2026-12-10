use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

/// Limits for the order book RPC server.
#[derive(Clone, Debug)]
pub struct Config {
    /// Durable admission, chain access, and operator settlement.
    pub admission: AdmissionConfig,
    /// HTTP listen address; use port zero to allocate a test port.
    pub listen_address: SocketAddr,
    /// Maximum live orders stored per condition, and the bound on maker projections one
    /// quote may be given. Admission refuses a condition holding more than this many live
    /// orders as full (`-32602`), and `getBook` reads at most this many plus one.
    pub max_live_orders: usize,
    /// Maximum makers one settlement may include. The engine stops its price-time sweep
    /// after this many makers, so a crossing taker is filled by the best-priced, earliest
    /// makers only; its remainder rests (`gtc`, `gtd`), is cancelled (`fak`), or refuses the
    /// order (`fok`). Bounds the gas of one `matchOrders` transaction.
    pub max_makers_per_match: usize,
    /// Count a maker's other live orders in the same asset against its balance at
    /// admission, so every resting order is fundable at once. `false` subtracts only the
    /// asset reserved by unresolved trades and lets one balance back several orders.
    pub strict_funding: bool,
    /// Maximum simultaneous matching jobs.
    pub max_concurrent_quotes: u32,
    /// Maximum simultaneous book reads (`getOrder`, `getOrders`, `getTrades`, `getBook`,
    /// `getCandles`, `health`). Reads own their own permits so queued submissions cannot
    /// starve them.
    pub max_concurrent_reads: u32,
    /// Maximum HTTP request body size in bytes.
    pub max_request_bytes: u32,
    /// Maximum open connections.
    pub max_connections: u32,
    /// Maximum time to drain HTTP requests and quote workers.
    pub shutdown_timeout: Duration,
    /// LMSR backstop: policy-permitted pools quoted for the residual of an immediate order.
    /// `None` disables the backstop; requests asking for one get a book-only fill.
    pub backstop: Option<BackstopConfig>,
}

impl Config {
    /// Server defaults around the required admission configuration.
    pub fn new(admission: AdmissionConfig) -> Self {
        Self {
            admission,
            backstop: None,
            listen_address: (Ipv4Addr::LOCALHOST, 8548).into(),
            max_live_orders: 1_000,
            max_makers_per_match: 20,
            strict_funding: true,
            max_concurrent_quotes: 4,
            max_concurrent_reads: 32,
            max_request_bytes: 1_048_576,
            max_connections: 100,
            shutdown_timeout: Duration::from_secs(10),
        }
    }

    /// Effective PostgreSQL pool size: one connection per concurrent submission or
    /// cancellation, one per concurrent read, plus two for the recovery worker (one holds
    /// its lease for the life of the worker, one does its writes).
    pub fn pool_size(&self) -> u32 {
        self.admission.pool_size.unwrap_or_else(|| {
            self.admission
                .max_concurrent_requests
                .saturating_add(self.max_concurrent_reads)
                .saturating_add(2)
        })
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.max_live_orders == 0 || self.max_live_orders > 10_000 {
            return Err("max_live_orders must be between 1 and 10000");
        }
        if self.max_makers_per_match == 0 || self.max_makers_per_match > 100 {
            return Err("max_makers_per_match must be between 1 and 100");
        }
        if self.max_concurrent_quotes == 0 || self.max_concurrent_quotes > 128 {
            return Err("max_concurrent_quotes must be between 1 and 128");
        }
        if self.max_concurrent_reads == 0 || self.max_concurrent_reads > 1024 {
            return Err("max_concurrent_reads must be between 1 and 1024");
        }
        if self.max_request_bytes == 0 || self.max_connections == 0 {
            return Err("request size and connection limits must be positive");
        }
        if self.shutdown_timeout.is_zero() {
            return Err("shutdown_timeout must be positive");
        }
        let admission = &self.admission;
        let settlement = &admission.settlement;
        if settlement.poll_interval.is_zero() {
            return Err("settlement poll interval must be positive");
        }
        if settlement.max_unmined == 0 || settlement.max_unmined > 64 {
            return Err("max_unmined settlements must be between 1 and 64");
        }
        if settlement.stuck_after < settlement.poll_interval {
            return Err("settlement stuck_after must be at least the poll interval");
        }
        if settlement.max_fee_per_gas == 0 {
            return Err("settlement max_fee_per_gas must be positive");
        }
        if settlement.max_receipt_misses == 0 {
            return Err("settlement max_receipt_misses must be positive");
        }
        if admission.exchange == alloy_primitives::Address::ZERO
            || admission.database_url.is_empty()
        {
            return Err("admission needs a database URL and nonzero Exchange address");
        }
        if admission.contracts.named().iter().any(|(_, address)| address.is_zero()) {
            return Err("every contracts address must be nonzero");
        }
        if admission.contracts.exchange != admission.exchange {
            return Err("contracts.exchange must equal the configured Exchange");
        }
        if !matches!(admission.rpc_url.scheme(), "http" | "https") {
            return Err("chain RPC URL must use HTTP or HTTPS");
        }
        if admission.max_concurrent_requests == 0
            || admission.max_concurrent_requests > 128
            || admission.request_timeout.is_zero()
        {
            return Err("admission needs 1..128 workers and a positive deadline");
        }
        if self.pool_size()
            < admission.max_concurrent_requests.saturating_add(self.max_concurrent_reads)
        {
            return Err(
                "database pool must have at least one connection per book request and read",
            );
        }
        if let Some(backstop) = &self.backstop {
            backstop.validate()?;
        }
        Ok(())
    }
}

/// LMSR backstop configuration: one `TradingPolicy`, the managed `BinaryLmsr` pools it
/// admits, and the key that signs its permits.
///
/// The service issues a permit for the part of an immediate (`fak`) order the book could not
/// fill; the trader executes `pool.buy`/`pool.sell` with it. Nothing is reserved on the pool
/// and the permit is best effort: it can expire or be invalidated before the trader submits.
#[derive(Clone, Debug)]
pub struct BackstopConfig {
    /// `TradingPolicy` contract every registered pool must be admitted by.
    pub policy: alloy_primitives::Address,
    /// Managed `BinaryLmsr` pools, one per binary condition. Validated at startup against the
    /// policy's settings; adding a pool requires a restart.
    pub pools: Vec<alloy_primitives::Address>,
    /// File containing the hexadecimal private key of the policy signer. Must not be the
    /// operator key: the policy signer carries treasury risk, the operator pays gas.
    pub signer_key_file: std::path::PathBuf,
    /// Permit lifetime from the pinned block's timestamp to `deadline`, 1 to 60 seconds.
    /// Clamped per pool to the policy's `maxLifetime`.
    pub lifetime: Duration,
}

impl BackstopConfig {
    /// Longest permit lifetime the policy contract accepts (`TradingPolicy.MAX_LIFETIME`).
    pub const MAX_LIFETIME: Duration = Duration::from_secs(60);

    /// Backstop defaults around the required policy, pools, and signer key: a thirty second
    /// permit lifetime.
    pub fn new(
        policy: alloy_primitives::Address,
        pools: Vec<alloy_primitives::Address>,
        signer_key_file: std::path::PathBuf,
    ) -> Self {
        Self { policy, pools, signer_key_file, lifetime: Duration::from_secs(30) }
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.policy == alloy_primitives::Address::ZERO {
            return Err("backstop policy address must be nonzero");
        }
        if self.pools.is_empty() {
            return Err("backstop needs at least one pool");
        }
        if self.pools.contains(&alloy_primitives::Address::ZERO) {
            return Err("backstop pool addresses must be nonzero");
        }
        let mut pools = self.pools.clone();
        pools.sort_unstable();
        pools.dedup();
        if pools.len() != self.pools.len() {
            return Err("backstop pools must be distinct");
        }
        if self.lifetime < Duration::from_secs(1) || self.lifetime > Self::MAX_LIFETIME {
            return Err("backstop lifetime must be between 1 and 60 seconds");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;

    use super::*;

    fn backstop() -> BackstopConfig {
        BackstopConfig::new(
            Address::repeat_byte(0x11),
            vec![Address::repeat_byte(0x22), Address::repeat_byte(0x33)],
            "/dev/null".into(),
        )
    }

    #[test]
    fn backstop_defaults_validate() {
        let config = backstop();
        assert_eq!(config.lifetime, Duration::from_secs(30));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn backstop_rejects_bad_pools_and_lifetimes() {
        let mut zero_policy = backstop();
        zero_policy.policy = Address::ZERO;
        assert_eq!(zero_policy.validate(), Err("backstop policy address must be nonzero"));
        let mut empty = backstop();
        empty.pools.clear();
        assert_eq!(empty.validate(), Err("backstop needs at least one pool"));
        let mut zero_pool = backstop();
        zero_pool.pools.push(Address::ZERO);
        assert_eq!(zero_pool.validate(), Err("backstop pool addresses must be nonzero"));
        let mut duplicate = backstop();
        duplicate.pools.push(Address::repeat_byte(0x22));
        assert_eq!(duplicate.validate(), Err("backstop pools must be distinct"));
        for lifetime in [Duration::ZERO, Duration::from_millis(999), Duration::from_secs(61)] {
            let mut config = backstop();
            config.lifetime = lifetime;
            assert_eq!(
                config.validate(),
                Err("backstop lifetime must be between 1 and 60 seconds"),
                "{lifetime:?}"
            );
        }
        let mut longest = backstop();
        longest.lifetime = BackstopConfig::MAX_LIFETIME;
        assert!(longest.validate().is_ok());
    }

    #[test]
    fn contracts_must_be_nonzero_and_name_the_configured_exchange() {
        let exchange = Address::repeat_byte(0xee);
        let contracts = crate::types::rpc::Contracts {
            binary_module: Address::repeat_byte(1),
            collateral_offramp: Address::repeat_byte(2),
            collateral_onramp: Address::repeat_byte(3),
            collateral_token: Address::repeat_byte(4),
            combinatorial_module: Address::repeat_byte(5),
            exchange,
            neg_risk_module: Address::repeat_byte(6),
            position_manager: Address::repeat_byte(7),
            router: Address::repeat_byte(8),
        };
        let config = |contracts| {
            Config::new(AdmissionConfig {
                settlement: SettlementConfig::new("/dev/null".into()),
                database_url: "postgres://localhost/book".into(),
                rpc_url: "http://127.0.0.1:8545".parse().unwrap(),
                chain_id: 31337,
                exchange,
                contracts,
                max_concurrent_requests: 4,
                request_timeout: Duration::from_secs(15),
                pool_size: None,
            })
        };
        assert_eq!(config(contracts).validate(), Ok(()));
        let other = crate::types::rpc::Contracts { exchange: Address::repeat_byte(9), ..contracts };
        assert_eq!(
            config(other).validate(),
            Err("contracts.exchange must equal the configured Exchange")
        );
        let zero = crate::types::rpc::Contracts { router: Address::ZERO, ..contracts };
        assert_eq!(config(zero).validate(), Err("every contracts address must be nonzero"));
    }
}

/// Persistent signed-order admission and settlement configuration.
#[derive(Clone, Debug)]
pub struct AdmissionConfig {
    /// Operator signing and recovery configuration.
    pub settlement: SettlementConfig,
    /// PostgreSQL connection string. The service uses its own orderbook schema.
    pub database_url: String,
    /// Ethereum HTTP RPC endpoint.
    pub rpc_url: url::Url,
    /// Expected chain ID; a mismatch prevents startup and admission.
    pub chain_id: u64,
    /// Exchange proxy address.
    pub exchange: alloy_primitives::Address,
    /// The market stack reported by `orderbook_getCapabilities`. `exchange` must equal
    /// [`Self::exchange`]; the collateral token, position manager, and module addresses are
    /// verified against the Exchange at startup.
    pub contracts: crate::types::rpc::Contracts,
    /// Maximum simultaneous admission or cancellation requests. Reads are bounded
    /// separately by [`Config::max_concurrent_reads`].
    pub max_concurrent_requests: u32,
    /// Deadline for a complete book request, including database and chain calls.
    pub request_timeout: Duration,
    /// PostgreSQL pool size. Defaults to the request and read limits plus the recovery
    /// worker's needs; see [`Config::pool_size`].
    pub pool_size: Option<u32>,
}

/// Transaction submission and durable recovery configuration.
///
/// Settlements are pipelined: up to [`Self::max_unmined`] signed transactions may be
/// outstanding without a receipt, each taking the next consecutive operator nonce. Pipelined
/// settlements can land in the same block, and a revert of nonce `N` does not affect `N+1`:
/// every settlement carries independent reservations and the Exchange re-validates each
/// match on chain. Only inclusion (a receipt at `latest`) frees a pipeline slot.
///
/// A settlement without a receipt for [`Self::stuck_after`] is replaced by a fee-bumped
/// envelope with the same calldata and nonce, at most [`Self::max_fee_bumps`] times and
/// never above [`Self::max_fee_per_gas`]. A bumped settlement reports `retrying` and a new
/// transaction hash until one of its envelopes is finalized.
#[derive(Clone, Debug)]
pub struct SettlementConfig {
    /// File containing a dedicated operator's hexadecimal private key.
    pub operator_key_file: std::path::PathBuf,
    /// Time between recovery passes. Unresolved records survive worker interruption.
    pub poll_interval: Duration,
    /// Maximum settlements committed without an observed receipt (`pending` or `retrying`).
    /// Admission rejects a crossing order with `pending` while the pipeline is full. `1`
    /// serializes settlements: each waits for the previous one to be mined.
    pub max_unmined: u32,
    /// Age of the current envelope, measured from its signing time, after which a settlement
    /// still without a receipt is fee-bumped instead of rebroadcast unchanged.
    pub stuck_after: Duration,
    /// Maximum replacement envelopes per settlement. Afterwards the latest bytes are
    /// rebroadcast unchanged until they are included or the nonce is consumed elsewhere.
    pub max_fee_bumps: u32,
    /// Ceiling for `maxFeePerGas` in wei on replacement envelopes. A bump that would exceed
    /// it is skipped and the current bytes are rebroadcast; the settlement is never abandoned
    /// for being underpriced.
    pub max_fee_per_gas: u128,
    /// Consecutive recovery passes in which a `mined` settlement's receipt must be absent
    /// before it is treated as reorged out and returned to unmined for rebroadcast. One
    /// missing read, from a lagging or load-balanced RPC node, is not a reorg; `1` disables
    /// the hysteresis.
    pub max_receipt_misses: u32,
}

impl SettlementConfig {
    /// Settlement defaults around the operator key: a one second recovery cadence, four
    /// unmined settlements, a thirty second stuck threshold, eight bumps, a 1000 gwei
    /// fee ceiling, and three receipt misses before a mined settlement is rebroadcast.
    pub fn new(operator_key_file: std::path::PathBuf) -> Self {
        Self {
            operator_key_file,
            poll_interval: Duration::from_secs(1),
            max_unmined: 4,
            stuck_after: Duration::from_secs(30),
            max_fee_bumps: 8,
            max_fee_per_gas: 1_000_000_000_000,
            max_receipt_misses: 3,
        }
    }
}
