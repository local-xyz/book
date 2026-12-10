//! Real Exchange harness: the repository's Solidity deployment fixture on Anvil, an isolated
//! PostgreSQL database per test, and the order book service over HTTP.
//!
//! Environment-backed tests are `#[ignore]`d. They need `forge` and `anvil` on `PATH`, a
//! committed `tests/` submodules (or `BOOK_CONTRACTS_PATH` naming the same layout), and
//! `ORDERBOOK_TEST_DATABASE_URL` naming a PostgreSQL database whose
//! role may create and drop sibling databases.

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy::{
    eips::BlockNumberOrTag,
    node_bindings::{Anvil, AnvilInstance},
    primitives::{Address, B256, Bytes, FixedBytes, U256},
    providers::{DynProvider, Provider, ProviderBuilder, ext::AnvilApi},
    rpc::types::{TransactionReceipt, TransactionRequest},
    signers::{SignerSync, local::PrivateKeySigner},
    sol,
    sol_types::{SolStruct, SolValue, eip712_domain},
};
use anyhow::{Context, Result, ensure};
use book_service::{
    AdmissionConfig, BackstopConfig, Config, OrderBookService, QuoteService, SettlementConfig,
    contracts::lmsr::{BinaryLmsr, TradingPolicy},
    exchange::{Exchange, ExchangeContract},
    rpc::{ABANDONED, OrderBookApiClient, REVERTED},
    storage::{OrderBookStorage, Page, SettlementRecord, SettlementStatus, TradeFilter},
    types::rpc::{
        BackstopRequest, Contracts, GetOrderParameters, GetTradesParameters, HealthDiagnostics,
        OrderEntry, OrderStatus, OrderType, PageParameters, Rejection, RejectionData,
        SortDirection, SubmitOrderParameters, SubmitOrderResponse, Trade, TradeSettlement,
        TradeStatus,
    },
};
use book_types::{
    ConditionId, EventId, MatchKind, Module, SHARE, Side, SignatureType, SignedOrder,
};
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use serde::Deserialize;
use serde_json::json;

/// Chain ID baked into the exported genesis.
pub(crate) const CHAIN_ID: u64 = 31337;
/// Private key of the LMSR backstop permit signer the fixture admits on its `TradingPolicy`:
/// Anvil's publicly known default account 8 (`0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f`),
/// distinct from the operator (account 0) and from every trader.
pub(crate) const BACKSTOP_SIGNER_KEY: &str =
    "0xdbda1821b80551c9d65939329250298aa3472ba22feea921c0cf5d620ea67b97";
/// Recovery worker cadence; tests poll the public API instead of sleeping for ticks.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Upper bound for any wait on the recovery worker or the node.
pub(crate) const WAIT: Duration = Duration::from_secs(20);

sol! {
    #[sol(rpc)]
    interface Balances {
        function balanceOf(address owner) external view returns (uint256);
        function balanceOf(address owner, uint256 id) external view returns (uint256);
    }

    #[sol(rpc)]
    interface Approvals {
        function approve(address spender, uint256 amount) external returns (bool);
        function setApprovalForAll(address operator, bool approved) external;
    }

    #[sol(rpc)]
    interface FixtureAccount {
        function isValidSignature(bytes32 digest, bytes signature) external view returns (bytes4);
    }

    struct ERC1271Sign { bytes32 digest; }
}

/// Addresses and position identifiers written by `GridExchangeFixture.test_export`.
/// Position identifiers are decimal strings; condition and event identifiers are the
/// left-aligned `bytes32` form the contracts' `Ids` library produces.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Fixture {
    pub account: Address,
    pub key_hash: B256,
    pub exchange: Address,
    pub operator: Address,
    pub collateral: Address,
    pub positions: Address,
    pub binary_module: Address,
    pub neg_risk_module: Address,
    pub combinatorial_module: Address,
    pub yes: String,
    pub no: String,
    /// Three-candidate negative-risk event; "Other" is condition index 3.
    pub event_id: B256,
    pub candidate0_yes: String,
    pub other_yes: String,
    /// Combinatorial condition prepared over the binary YES and candidate 0 YES.
    pub combo_prepared: B256,
    /// Combinatorial condition over `combo_unprepared_legs`, computed but never prepared.
    pub combo_unprepared: B256,
    pub combo_unprepared_legs: Vec<B256>,
    /// `TradingPolicy` the backstop pool is admitted to and permanently bound to.
    pub backstop_policy: Address,
    /// Managed, funded `BinaryLmsr` on the binary condition (`yes`/`no`).
    pub backstop_pool: Address,
    /// Permit signer admitted in the policy settings; the address of [`BACKSTOP_SIGNER_KEY`].
    pub backstop_signer: Address,
    /// Binary resolver admitted in the policy settings (the fixture's `oracle`).
    pub backstop_resolver: Address,
    /// Pool owner: seeds it, may pause and resume it, receives inventory on close.
    pub backstop_funder: Address,
    /// May pause the pool and stop it on the policy; cannot resume.
    pub backstop_guardian: Address,
    /// Exclusive trading cutoff of the pool (unix seconds).
    pub backstop_cutoff: u64,
}

struct Exported {
    fixture: Fixture,
    alloc: serde_json::Value,
}

static EXPORTED: OnceLock<Result<Exported, String>> = OnceLock::new();

/// Run the Foundry fixture export once per test process. The pinned contracts checkout is
/// read-only; the fixture's build artifacts land in a revision-keyed cache under the system
/// temporary directory so repeated runs skip recompilation.
fn export_fixture() -> Result<&'static Exported> {
    match EXPORTED.get_or_init(|| run_export().map_err(|error| format!("{error:#}"))) {
        Ok(exported) => Ok(exported),
        Err(error) => anyhow::bail!("{error}"),
    }
}

/// Solidity sources the fixture compiles against: `BOOK_CONTRACTS_PATH` when set, otherwise the
/// pinned repositories under `tests/` in this workspace.
fn contracts_path() -> Result<PathBuf> {
    let path = match std::env::var_os("BOOK_CONTRACTS_PATH") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests"),
    };
    path.canonicalize()
        .with_context(|| format!("contracts directory {} is missing", path.display()))
}

/// Refuse uninitialized, changed, or dirty contract source checkouts.
fn check_contracts(contracts: &std::path::Path) -> Result<()> {
    for name in ["account", "markets", "lmsr"] {
        let path = contracts.join(name);
        let output =
            Command::new("git").arg("-C").arg(&path).args(["status", "--porcelain"]).output()?;
        ensure!(output.status.success(), "missing contract checkout {}", path.display());
        ensure!(output.stdout.is_empty(), "contract checkout {} must be clean", path.display());
        let output = Command::new("git")
            .arg("-C")
            .arg(&path)
            .args(["submodule", "status", "--recursive"])
            .output()?;
        ensure!(output.status.success(), "cannot read nested contract pins");
        ensure!(
            std::str::from_utf8(&output.stdout)?.lines().all(|line| line.starts_with(' ')),
            "initialize nested contract pins with make contracts-init"
        );
    }
    Ok(())
}

fn run_export() -> Result<Exported> {
    let contracts = contracts_path()?;
    check_contracts(&contracts)?;
    let directory = tempfile::tempdir()?;
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let build = directory.path().join("build");
    let market = contracts.join("markets");
    let account = contracts.join("account");
    // One market type universe for the Exchange fixture and LMSR. Account is
    // deployed from its separately compiled artifact, matching Relay's compiler settings.
    let remappings = vec![
        format!("@polymarket-v2/src/={}/src/", market.display()),
        format!("@market/src/={}/src/", market.display()),
        format!("@market/deploy/={}/deploy/", market.display()),
        format!("src/={}/src/", market.display()),
        format!("lib/={}/lib/", market.display()),
        format!("@solady/={}/lib/solady/", market.display()),
        format!("solady/={}/lib/solady/src/", market.display()),
        format!("forge-std/={}/lib/forge-std/src/", market.display()),
        format!("@forge-std/={}/lib/forge-std/", market.display()),
        format!(
            "@openzeppelin/contracts@5.0.2/={}/lib/openzeppelin-contracts-5.0.2/contracts/",
            market.display()
        ),
        format!("lmsr/={}/lmsr/src/", contracts.display()),
    ];
    let quoted_dir = serde_json::to_string(directory.path())?;
    let config = format!(
        "[profile.default]\nsolc_version=\"0.8.34\"\nevm_version=\"prague\"\noptimizer=true\noptimizer_runs=200\nauto_detect_remappings=false\nbytecode_hash=\"none\"\ncbor_metadata=false\nsrc={fixtures}\ntest={fixtures}\nout={out}\ncache_path={cache}\nremappings={remappings}\nallow_paths=[{contracts}]\nfs_permissions=[{{access=\"read-write\",path={quoted_dir}}},{{access=\"read\",path={account_artifacts}}}]\n",
        account_artifacts = serde_json::to_string(&account.join("out"))?,
        fixtures = serde_json::to_string(&fixtures)?,
        out = serde_json::to_string(&build.join("out"))?,
        cache = serde_json::to_string(&build.join("cache"))?,
        remappings = serde_json::to_string(&remappings)?,
        contracts = serde_json::to_string(&contracts)?,
    );
    let config_path = directory.path().join("foundry.toml");
    fs::write(&config_path, config)?;
    let output = Command::new("forge")
        .args(["test", "--config-path"])
        .arg(config_path)
        .args(["--match-contract", "GridExchangeFixture", "--match-test", "test_export"])
        .env("BOOK_EXCHANGE_FIXTURE", directory.path())
        .env("BOOK_ACCOUNT_ARTIFACT", account.join("out/GridAccount.sol/GridAccount.json"))
        .output()
        .context("forge must be on PATH")?;
    ensure!(
        output.status.success(),
        "fixture export failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let fixture = serde_json::from_slice(&fs::read(directory.path().join("fixture.json"))?)?;
    let alloc = serde_json::from_slice(&fs::read(directory.path().join("alloc.json"))?)?;
    Ok(Exported { fixture, alloc })
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// Write `signer`'s private key as a `0x`-prefixed hex file the service's key-file options
/// accept, readable by the owner only.
fn write_key_file(
    directory: &std::path::Path,
    name: &str,
    signer: &PrivateKeySigner,
) -> Result<PathBuf> {
    let path = directory.join(name);
    fs::write(&path, format!("{:#x}", signer.to_bytes()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(path)
}

/// Build and sign an EOA order for the fixture Exchange.
pub(crate) fn signed_order(
    signer: &PrivateKeySigner,
    exchange: Address,
    token: U256,
    side: Side,
    maker: u64,
    taker: u64,
    salt: u64,
) -> Result<SignedOrder> {
    let mut order = SignedOrder {
        salt: U256::from(salt),
        maker: signer.address(),
        signer: signer.address(),
        token_id: token,
        maker_amount: U256::from(maker),
        taker_amount: U256::from(taker),
        side,
        signature_type: SignatureType::Eoa,
        timestamp: U256::ZERO,
        metadata: B256::ZERO,
        builder: B256::ZERO,
        signature: Bytes::new(),
    };
    order.signature =
        signer.sign_hash_sync(&order.signing_hash(CHAIN_ID, exchange))?.as_bytes().into();
    Ok(order)
}

/// Sign `digest` the way the fixture's Grid account validates ERC-1271 signatures through
/// the Exchange checker: the key signs the account-domain `ERC1271Sign` wrapper, followed by
/// the key hash and a `prehash = false` flag.
pub(crate) fn erc1271_signature(
    key: &PrivateKeySigner,
    fixture: &Fixture,
    digest: B256,
) -> Result<Bytes> {
    let wrapped = ERC1271Sign { digest }
        .eip712_signing_hash(&eip712_domain! { verifying_contract: fixture.account, });
    let mut signature = key.sign_hash_sync(&wrapped)?.as_bytes().to_vec();
    signature.extend_from_slice(fixture.key_hash.as_slice());
    signature.push(0);
    Ok(signature.into())
}

/// A JSON-RPC call failure decoded into its code and structured rejection.
pub(crate) fn rejection(error: &jsonrpsee::core::client::Error) -> (i32, Option<Rejection>) {
    match error {
        jsonrpsee::core::client::Error::Call(object) => {
            let data = object
                .data()
                .and_then(|raw| serde_json::from_str::<RejectionData>(raw.get()).ok())
                .map(|data| data.rejection);
            (object.code(), data)
        }
        other => panic!("expected a JSON-RPC call error, got {other:?}"),
    }
}

/// One Anvil node loaded with the fixture genesis, with the test operator authorized.
pub(crate) struct Chain {
    _directory: tempfile::TempDir,
    pub anvil: AnvilInstance,
    pub provider: DynProvider,
    pub fixture: Fixture,
    /// Operator signer authorized by the fixture admin; its key is in `key_file`.
    pub signer: PrivateKeySigner,
    pub key_file: PathBuf,
    /// LMSR backstop permit signer admitted on the fixture's policy; its key is in
    /// `backstop_key_file`, formatted like `key_file` for `--backstop-signer-key-file`.
    pub backstop_signer: PrivateKeySigner,
    pub backstop_key_file: PathBuf,
    pub yes: U256,
    pub no: U256,
    /// The binary condition.
    pub condition: ConditionId,
    /// The negative-risk event and its conditions, "Other" last.
    pub event: EventId,
    pub candidates: Vec<ConditionId>,
    pub other: ConditionId,
    pub combo_prepared: ConditionId,
    pub combo_unprepared: ConditionId,
    pub combo_unprepared_legs: Vec<U256>,
    pub bob: PrivateKeySigner,
    pub carla: PrivateKeySigner,
    salt: AtomicU64,
}

/// A chain plus one disposable database and the configuration pointing a service at both.
pub(crate) struct Harness {
    pub chain: Chain,
    pub config: Config,
    database_name: String,
    admin: sqlx::PgPool,
    /// The service's ledger, opened on first use (after a service has migrated it).
    ledger: tokio::sync::OnceCell<OrderBookStorage>,
}

impl std::ops::Deref for Harness {
    type Target = Chain;
    fn deref(&self) -> &Chain {
        &self.chain
    }
}

impl Chain {
    /// Export the fixture, launch Anvil, and authorize the operator.
    pub(crate) async fn new() -> Result<Self> {
        let exported = export_fixture()?;
        let fixture = exported.fixture.clone();
        let directory = tempfile::tempdir()?;
        let genesis = directory.path().join("genesis.json");
        fs::write(
            &genesis,
            serde_json::to_vec(&json!({"alloc": exported.alloc, "config": {"chainId": CHAIN_ID}}))?,
        )?;
        let anvil = Anvil::new().chain_id(CHAIN_ID).arg("--init").arg(&genesis).try_spawn()?;
        let provider = ProviderBuilder::new().connect_http(anvil.endpoint_url()).erased();
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        provider.anvil_set_balance(signer.address(), U256::from(10u64.pow(18))).await?;
        provider.anvil_impersonate_account(fixture.operator).await?;
        provider.anvil_set_balance(fixture.operator, U256::from(10u64.pow(18))).await?;
        let contract = ExchangeContract::new(fixture.exchange, provider.clone());
        let authorization = contract
            .addOperator(signer.address())
            .from(fixture.operator)
            .send()
            .await?
            .get_receipt()
            .await?;
        ensure!(authorization.status(), "operator authorization reverted");
        let key_file = write_key_file(directory.path(), "operator.key", &signer)?;
        let backstop_signer: PrivateKeySigner = BACKSTOP_SIGNER_KEY.parse()?;
        ensure!(
            backstop_signer.address() == fixture.backstop_signer,
            "BACKSTOP_SIGNER_KEY must be the key of the fixture's admitted permit signer {}",
            fixture.backstop_signer
        );
        ensure!(
            backstop_signer.address() != signer.address()
                && backstop_signer.address() != fixture.operator,
            "the backstop signer must differ from the operator"
        );
        let backstop_key_file = write_key_file(directory.path(), "backstop.key", &backstop_signer)?;
        let yes = U256::from_str_radix(&fixture.yes, 10)?;
        let no = U256::from_str_radix(&fixture.no, 10)?;
        let condition = ConditionId::from_position(yes);
        ensure!(condition.position_id(1) == no, "fixture outcomes are not one condition");
        ensure!(condition.module() == Some(Module::Binary), "binary condition module byte");
        ensure!(condition.arity() == 0 && condition.index() == 0, "binary condition shape");

        // The pure identifier helpers must reproduce what the contracts derived.
        let event = EventId(FixedBytes::from_slice(&fixture.event_id[..29]));
        ensure!(fixture.event_id[29..].iter().all(|byte| *byte == 0), "event id padding");
        ensure!(event.module() == Some(Module::NegRisk), "negative-risk event module byte");
        ensure!(event.arity() == 3, "fixture event has three candidates");
        let candidates: Vec<ConditionId> = event.conditions().collect();
        ensure!(candidates.len() == 4, "three candidates plus Other");
        let other = event.other();
        ensure!(candidates[3] == other, "Other is the last derived condition");
        ensure!(
            candidates[0].position_id(0) == U256::from_str_radix(&fixture.candidate0_yes, 10)?,
            "EventId::condition(0) reproduces the chain's candidate 0 YES"
        );
        ensure!(
            other.position_id(0) == U256::from_str_radix(&fixture.other_yes, 10)?,
            "EventId::other reproduces the chain's Other YES"
        );
        ensure!(other.is_other() && !candidates[0].is_other(), "is_other");
        ensure!(candidates.iter().all(|c| c.event_id() == event), "event_id round trip");
        let combo_prepared = ConditionId::from_bytes32(fixture.combo_prepared)?;
        let combo_unprepared = ConditionId::from_bytes32(fixture.combo_unprepared)?;
        for combo in [combo_prepared, combo_unprepared] {
            ensure!(combo.module() == Some(Module::Combinatorial), "combinatorial module byte");
            ensure!(combo.arity() == 0 && combo.index() == 0, "combinatorial condition shape");
        }
        let combo_unprepared_legs: Vec<U256> =
            fixture.combo_unprepared_legs.iter().map(|leg| U256::from_be_bytes(leg.0)).collect();
        ensure!(combo_unprepared_legs == [no], "unprepared legs are the binary NO");
        // The module bytes dispatch to the deployed modules the fixture exported.
        let manager = book_service::contracts::market::PositionManager::new(
            fixture.positions,
            provider.clone(),
        );
        for (module, address) in [
            (Module::Binary, fixture.binary_module),
            (Module::NegRisk, fixture.neg_risk_module),
            (Module::Combinatorial, fixture.combinatorial_module),
        ] {
            let registered = manager.moduleById(U256::from(module.id())).call().await?;
            ensure!(registered == address, "{module:?} is registered at {address}");
        }

        // The backstop pool is admitted, open, bound to the policy, and signed for by the key
        // this harness holds; a fixture that drifts from the deploy sequence fails here.
        let policy = TradingPolicy::new(fixture.backstop_policy, provider.clone());
        let pool = BinaryLmsr::new(fixture.backstop_pool, provider.clone());
        policy
            .checkMarket(fixture.backstop_pool)
            .call()
            .await
            .context("backstop pool fails TradingPolicy.checkMarket")?;
        let settings = policy.settings(fixture.backstop_pool).call().await?;
        ensure!(settings.signer == fixture.backstop_signer, "policy settings name the signer");
        ensure!(settings.kind == 0, "backstop pool is admitted as a binary market");
        ensure!(settings.binaryResolver == fixture.backstop_resolver, "admitted resolver");
        ensure!(settings.maxLifetime == 60 && settings.maxSlippageBps == 100, "permit terms");
        ensure!(settings.maxAmount == U256::from(1_000_000_000_000u64), "permit input cap");
        ensure!(!policy.generation(fixture.backstop_pool).call().await?.is_zero(), "admitted");
        ensure!(
            pool.conditionId().call().await?.0.as_slice() == condition.0.as_slice(),
            "backstop pool trades the binary condition"
        );
        ensure!(pool.policySigner().call().await? == fixture.backstop_policy, "pool signer");
        ensure!(pool.admission().call().await? == fixture.backstop_policy, "pool admission");
        ensure!(pool.owner().call().await? == fixture.backstop_funder, "pool owner");
        ensure!(pool.guardian().call().await? == fixture.backstop_guardian, "pool guardian");
        ensure!(pool.cutoff().call().await? == U256::from(fixture.backstop_cutoff), "cutoff");
        ensure!(!pool.paused().call().await?, "backstop pool is open");
        ensure!(!pool.bWad().call().await?.is_zero(), "backstop pool is funded");
        for outcome in [yes, no] {
            let inventory = Balances::new(fixture.positions, provider.clone())
                .balanceOf_1(fixture.backstop_pool, outcome)
                .call()
                .await?;
            ensure!(!inventory.is_zero(), "backstop pool holds inventory in {outcome}");
        }
        Ok(Self {
            _directory: directory,
            anvil,
            provider,
            fixture,
            signer,
            key_file,
            backstop_signer,
            backstop_key_file,
            yes,
            no,
            condition,
            event,
            candidates,
            other,
            combo_prepared,
            combo_unprepared,
            combo_unprepared_legs,
            bob: PrivateKeySigner::from_bytes(&B256::from(U256::from(0xB0Bu64)))?,
            carla: PrivateKeySigner::from_bytes(&B256::from(U256::from(0xCA414u64)))?,
            salt: AtomicU64::new(1),
        })
    }

    /// Backstop configuration for this chain: the fixture's policy and pool, the harness's
    /// permit signer key file, and a thirty second permit lifetime.
    pub(crate) fn backstop_config(&self) -> BackstopConfig {
        BackstopConfig {
            lifetime: Duration::from_secs(30),
            ..BackstopConfig::new(
                self.fixture.backstop_policy,
                vec![self.fixture.backstop_pool],
                self.backstop_key_file.clone(),
            )
        }
    }

    /// The fixture's market stack. The fixture deploys no router or collateral ramps, and
    /// the service cannot check them on chain, so they are fixed placeholders.
    pub(crate) fn contracts(&self) -> Contracts {
        Contracts {
            binary_module: self.fixture.binary_module,
            collateral_offramp: Address::repeat_byte(0x0f),
            collateral_onramp: Address::repeat_byte(0x0e),
            collateral_token: self.fixture.collateral,
            combinatorial_module: self.fixture.combinatorial_module,
            exchange: self.fixture.exchange,
            neg_risk_module: self.fixture.neg_risk_module,
            position_manager: self.fixture.positions,
            router: Address::repeat_byte(0x0d),
        }
    }

    /// Service configuration for this chain and `database_url`.
    pub(crate) fn config(&self, database_url: &str) -> Result<Config> {
        Ok(Config {
            listen_address: "127.0.0.1:0".parse()?,
            ..Config::new(AdmissionConfig {
                settlement: SettlementConfig {
                    poll_interval: POLL_INTERVAL,
                    ..SettlementConfig::new(self.key_file.clone())
                },
                database_url: database_url.to_owned(),
                rpc_url: self.anvil.endpoint_url(),
                chain_id: CHAIN_ID,
                exchange: self.fixture.exchange,
                contracts: self.contracts(),
                max_concurrent_requests: 16,
                request_timeout: Duration::from_secs(30),
                pool_size: None,
            })
        })
    }
}

/// Route the services' traces to the test's captured output, shown when a test fails, so an
/// internal error is reported with its cause. `RUST_LOG` overrides the default filter.
fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,book_service=debug"));
    // Only the first harness installs it; later calls find the global subscriber set.
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_test_writer().try_init();
}

impl Harness {
    /// Launch a chain and create a database named after `label`.
    pub(crate) async fn new(label: &str) -> Result<Self> {
        init_tracing();
        let base_url = std::env::var("ORDERBOOK_TEST_DATABASE_URL")
            .context("set ORDERBOOK_TEST_DATABASE_URL to a disposable PostgreSQL database")?;
        let chain = Chain::new().await?;
        let admin = sqlx::PgPool::connect(&base_url).await?;
        let suffix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let database_name = format!("grid_ob_{label}_{suffix}");
        sqlx::query(&format!("CREATE DATABASE {database_name}")).execute(&admin).await?;
        let mut isolated: url::Url = base_url.parse()?;
        isolated.set_path(&database_name);
        let database_url = isolated.to_string();
        let config = chain.config(&database_url)?;
        Ok(Self { chain, config, database_name, admin, ledger: Default::default() })
    }

    /// Enable the LMSR backstop on the fixture's policy and pool for services started next.
    pub(crate) fn with_backstop(mut self) -> Self {
        self.config.backstop = Some(self.chain.backstop_config());
        self
    }

    /// Start a service on this harness's database and chain and connect a client to it.
    pub(crate) async fn start(&self) -> Result<(OrderBookService, HttpClient)> {
        let service = OrderBookService::start(self.config.clone()).await?;
        let client =
            HttpClientBuilder::default().build(format!("http://{}", service.local_addr()))?;
        Ok((service, client))
    }

    /// The service's durable ledger: what the wire projects trades from.
    pub(crate) async fn ledger(&self) -> Result<&OrderBookStorage> {
        self.ledger
            .get_or_try_init(|| {
                OrderBookStorage::connect(
                    &self.config.admission.database_url,
                    CHAIN_ID,
                    self.fixture.exchange,
                    2,
                )
            })
            .await
            .map_err(Into::into)
    }

    /// The ledger record at `sequence`.
    async fn record_at(&self, sequence: u64) -> Result<SettlementRecord> {
        let page = Page { index: Some(i64::try_from(sequence)? - 1), limit: 1, ascending: true };
        self.ledger()
            .await?
            .list_settlements(&TradeFilter::default(), &page)
            .await?
            .pop()
            .filter(|record| record.sequence_u64() == sequence)
            .with_context(|| format!("no settlement at sequence {sequence}"))
    }

    /// `trade` with the ledger fields the wire does not carry.
    pub(crate) async fn settled(&self, trade: &Trade) -> Result<Settled> {
        Ok(Settled::new(trade.clone(), self.record_at(trade.sequence).await?))
    }

    /// Every trade known to the service, oldest first, with its ledger fields.
    pub(crate) async fn all_settled(&self, client: &HttpClient) -> Result<Vec<Settled>> {
        let mut settled = Vec::new();
        for trade in all_trades(client).await? {
            settled.push(self.settled(&trade).await?);
        }
        Ok(settled)
    }

    /// The trade at `sequence` as `getTrades` reports it under its `id`, paired with the
    /// ledger record it was projected from and checked against it ([`check_projection`]).
    /// `None` when the settlement moved between the reads.
    async fn observe(&self, client: &HttpClient, sequence: u64) -> Result<Option<Settled>> {
        let before = self.record_at(sequence).await?;
        let trade = trade_by_id(client, before.trade_id(), None).await?;
        let filtered = trade_by_id(client, trade.id, Some(trade.status())).await;
        let after = self.record_at(sequence).await?;
        if (before.status, before.transaction_hash) != (after.status, after.transaction_hash) {
            return Ok(None);
        }
        check_projection(&trade, &after);
        assert_eq!(filtered?, trade, "the status filter selects the trade");
        Ok(Some(Settled::new(trade, after)))
    }

    /// Poll until the trade at `sequence` satisfies `done`. Trades are located by sequence
    /// because a fee bump changes their transaction hash.
    pub(crate) async fn await_sequence(
        &self,
        client: &HttpClient,
        sequence: u64,
        what: &str,
        done: impl Fn(&Settled) -> bool,
    ) -> Result<Settled> {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Some(settled) = self.observe(client, sequence).await?
                    && done(&settled)
                {
                    return Ok::<_, anyhow::Error>(settled);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .with_context(|| format!("trade {sequence} never became {what}"))?
    }

    /// Poll until the settlement with envelope `transaction_hash` is `status` in the ledger,
    /// with `getTrades` reporting the union variant that status projects to.
    pub(crate) async fn await_trade(
        &self,
        client: &HttpClient,
        transaction_hash: B256,
        status: SettlementStatus,
    ) -> Result<Settled> {
        let record = self
            .ledger()
            .await?
            .settlement(transaction_hash)
            .await?
            .with_context(|| format!("no settlement under {transaction_hash}"))?;
        self.await_sequence(client, record.sequence_u64(), &format!("{status:?}"), |settled| {
            settled.status == status
        })
        .await
    }

    /// Drop the database. Anvil and the temporary directory go with the chain.
    pub(crate) async fn finish(self) -> Result<()> {
        let Self { chain, admin, database_name, ledger, .. } = self;
        if let Some(ledger) = ledger.into_inner() {
            drop(ledger);
        }
        drop(chain);
        sqlx::query(&format!("DROP DATABASE {database_name} WITH (FORCE)")).execute(&admin).await?;
        admin.close().await;
        Ok(())
    }
}

impl Chain {
    pub(crate) fn exchange(&self) -> ExchangeContract::ExchangeInstance<DynProvider> {
        ExchangeContract::new(self.fixture.exchange, self.provider.clone())
    }

    /// The `TradingPolicy` the backstop pool is admitted to.
    pub(crate) fn backstop_policy(&self) -> TradingPolicy::TradingPolicyInstance<DynProvider> {
        TradingPolicy::new(self.fixture.backstop_policy, self.provider.clone())
    }

    /// The managed `BinaryLmsr` backstop pool on the binary condition.
    pub(crate) fn backstop_pool(&self) -> BinaryLmsr::BinaryLmsrInstance<DynProvider> {
        BinaryLmsr::new(self.fixture.backstop_pool, self.provider.clone())
    }

    fn next_salt(&self) -> u64 {
        self.salt.fetch_add(1, Ordering::Relaxed)
    }

    /// Hash under which the Exchange and the service identify `order`.
    pub(crate) fn hash(&self, order: &SignedOrder) -> B256 {
        order.signing_hash(CHAIN_ID, self.fixture.exchange)
    }

    /// Buy `shares` whole shares of `token` at `price` micro-collateral per share.
    pub(crate) fn buy(
        &self,
        signer: &PrivateKeySigner,
        token: U256,
        shares: u64,
        price: u64,
    ) -> Result<SignedOrder> {
        signed_order(
            signer,
            self.fixture.exchange,
            token,
            Side::Buy,
            shares * price,
            shares * SHARE,
            self.next_salt(),
        )
    }

    /// Sell `shares` whole shares of `token` at `price` micro-collateral per share.
    pub(crate) fn sell(
        &self,
        signer: &PrivateKeySigner,
        token: U256,
        shares: u64,
        price: u64,
    ) -> Result<SignedOrder> {
        signed_order(
            signer,
            self.fixture.exchange,
            token,
            Side::Sell,
            shares * SHARE,
            shares * price,
            self.next_salt(),
        )
    }

    /// Re-sign `order` as the fixture's Grid account using the account's `carla` key.
    pub(crate) fn as_account(&self, mut order: SignedOrder) -> Result<SignedOrder> {
        order.maker = self.fixture.account;
        order.signer = self.fixture.account;
        order.signature_type = SignatureType::Erc1271;
        order.signature = erc1271_signature(&self.carla, &self.fixture, self.hash(&order))?;
        Ok(order)
    }

    /// Fund an impersonated account with gas so it can send transactions directly.
    pub(crate) async fn impersonate(&self, account: Address) -> Result<()> {
        self.provider.anvil_impersonate_account(account).await?;
        self.provider.anvil_set_balance(account, U256::from(10u64.pow(18))).await?;
        Ok(())
    }

    /// Collateral balance of `owner`.
    pub(crate) async fn collateral_balance(&self, owner: Address) -> Result<U256> {
        Ok(Balances::new(self.fixture.collateral, &self.provider).balanceOf_0(owner).call().await?)
    }

    /// On-chain fill state of an order.
    pub(crate) async fn order_status(&self, hash: B256) -> Result<(bool, U256)> {
        let status = self.exchange().getOrderStatus(hash).call().await?;
        Ok((status.filled, U256::from(status.remaining)))
    }

    /// Mine until the node reports the receipt's inclusion height as finalized. If the
    /// transaction is still in the pool, one block is mined first; if it is not known to the
    /// node yet, this waits for the recovery worker to broadcast it.
    pub(crate) async fn finalize_transaction(&self, hash: B256) -> Result<TransactionReceipt> {
        tokio::time::timeout(WAIT, async {
            loop {
                if self.provider.get_transaction_by_hash(hash).await?.is_some() {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("transaction was never broadcast to the node")??;
        if self.provider.get_transaction_receipt(hash).await?.is_none() {
            self.provider.anvil_mine(Some(1), None).await?;
        }
        let receipt = self
            .provider
            .get_transaction_receipt(hash)
            .await?
            .context("transaction was not mined")?;
        let inclusion = receipt.block_number.context("receipt has no inclusion height")?;
        for _ in 0..8 {
            let finalized = self
                .provider
                .get_block_by_number(BlockNumberOrTag::Finalized)
                .await?
                .context("Anvil did not expose a finalized head")?;
            if finalized.header.number >= inclusion {
                return Ok(receipt);
            }
            // Anvil reports `finalized` as `latest - 64` (clamped at genesis).
            let latest = self.provider.get_block_number().await?;
            let gap = (inclusion + 64).saturating_sub(latest).max(1);
            self.provider.anvil_mine(Some(gap), None).await?;
        }
        anyhow::bail!("Anvil did not finalize the transaction");
    }
}

/// Submit with the given policy.
pub(crate) async fn submit(
    client: &HttpClient,
    order: SignedOrder,
    order_type: OrderType,
    expiration: Option<u64>,
    post_only: Option<bool>,
) -> Result<SubmitOrderResponse, jsonrpsee::core::client::Error> {
    client
        .submit_order(SubmitOrderParameters {
            authorization: None,
            expiration,
            order,
            order_type,
            post_only,
            routing: None,
            backstop: None,
        })
        .await
}

/// Submit with a backstop request for the residual, accepting `slippage_bps` below the quote.
pub(crate) async fn submit_backstop(
    client: &HttpClient,
    order: SignedOrder,
    order_type: OrderType,
    slippage_bps: u16,
) -> Result<SubmitOrderResponse, jsonrpsee::core::client::Error> {
    client
        .submit_order(SubmitOrderParameters {
            authorization: None,
            expiration: None,
            order,
            order_type,
            post_only: None,
            routing: None,
            backstop: Some(BackstopRequest { slippage_bps }),
        })
        .await
}

/// Submit a resting GTC order.
pub(crate) async fn gtc(
    client: &HttpClient,
    order: SignedOrder,
) -> Result<SubmitOrderResponse, jsonrpsee::core::client::Error> {
    submit(client, order, OrderType::Gtc, None, None).await
}

/// Every trade known to the service, oldest first.
pub(crate) async fn all_trades(client: &HttpClient) -> Result<Vec<Trade>> {
    Ok(client
        .get_trades(GetTradesParameters {
            account: None,
            condition_id: None,
            hash: None,
            id: None,
            status: None,
            page: PageParameters { index: None, limit: 1000, sort: SortDirection::Asc },
        })
        .await?)
}

/// The operator diagnostics `orderbook_health` carries.
pub(crate) async fn diagnostics(client: &HttpClient) -> Result<HealthDiagnostics> {
    client.health().await?.diagnostics.context("health carries diagnostics")
}

/// The trade `getTrades` reports under `id`, as `waitForTrade` asks for it, optionally
/// filtered by `status` too.
pub(crate) async fn trade_by_id(
    client: &HttpClient,
    id: B256,
    status: Option<TradeStatus>,
) -> Result<Trade> {
    let mut trades = client
        .get_trades(GetTradesParameters {
            account: None,
            condition_id: None,
            hash: None,
            id: Some(id),
            status,
            page: PageParameters { index: None, limit: 1, sort: SortDirection::Desc },
        })
        .await?;
    ensure!(trades.len() == 1, "getTrades id {id} returned {} trades", trades.len());
    Ok(trades.remove(0))
}

/// The wire trade is the ledger record's projection: its id, settler, and the union
/// variant's fields, with `bundleId` the settlement's transaction hash.
pub(crate) fn check_projection(trade: &Trade, record: &SettlementRecord) {
    assert_eq!(trade.id, record.trade_id());
    assert_eq!(trade.sequence, record.sequence_u64());
    assert_eq!(trade.settler, record.operator);
    assert_eq!(trade.backstop, None);
    let bundle_id = format!("{:#x}", record.transaction_hash);
    let expected = match record.status {
        SettlementStatus::Pending => TradeSettlement::Pending {},
        SettlementStatus::Retrying | SettlementStatus::Mined => {
            TradeSettlement::Submitted { bundle_id }
        }
        SettlementStatus::Confirmed => TradeSettlement::Confirmed {
            bundle_id: Some(bundle_id),
            timestamp: record.confirmed_at.expect("a confirmed settlement records its time"),
            transaction_hash: Some(record.transaction_hash),
        },
        SettlementStatus::Reverted if record.receipt.is_some() => {
            TradeSettlement::Failed { bundle_id: Some(bundle_id), reason: REVERTED.into() }
        }
        SettlementStatus::Reverted => {
            TradeSettlement::Failed { bundle_id: None, reason: ABANDONED.into() }
        }
    };
    assert_eq!(trade.settlement, expected, "trade {}", trade.sequence);
}

/// A wire trade and the ledger fields behind it that the wire does not carry.
#[derive(Clone, Debug)]
pub(crate) struct Settled {
    /// The trade as `getTrades` or `submitOrder` reported it.
    pub trade: Trade,
    /// The current envelope hash.
    pub transaction_hash: B256,
    /// Ledger status, finer than the wire's.
    pub status: SettlementStatus,
    /// Fee-bumped replacements so far.
    pub attempt: u32,
    /// When the finalized receipt was applied.
    pub confirmed_at: Option<u64>,
    /// When the settlement was committed.
    pub timestamp: u64,
}

impl Settled {
    fn new(trade: Trade, record: SettlementRecord) -> Self {
        Self {
            trade,
            transaction_hash: record.transaction_hash,
            status: record.status,
            attempt: record.attempt,
            confirmed_at: record.confirmed_at,
            timestamp: record.committed_at,
        }
    }
}

impl std::ops::Deref for Settled {
    type Target = Trade;
    fn deref(&self) -> &Trade {
        &self.trade
    }
}

/// Poll `getOrder` until `hash` reports `status`. Recovery closes the parties it blames in
/// a transaction after the one that finalizes their settlement, so a lookup right after a
/// trade turned `failed` may precede the close.
pub(crate) async fn await_order_status(
    client: &HttpClient,
    hash: B256,
    status: OrderStatus,
) -> Result<OrderEntry> {
    tokio::time::timeout(WAIT, async {
        loop {
            let entry = client.get_order(GetOrderParameters { authorization: None, hash }).await?;
            if entry.status == status {
                return Ok::<_, anyhow::Error>(entry);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("order {hash} never reached {status:?}"))?
}

/// Wait until the operator clock has moved strictly past `second`, so an order accepted next
/// has a later `receivedAt` than one accepted at `second`.
pub(crate) async fn next_second(second: u64) {
    while unix_now() <= second {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// `abi.encode(Permit, signature)`: the `authorization` bytes `BinaryLmsr.buy`/`sell` forward
/// to `TradingPolicy.isValidSignature`, signed by `signer` over the policy's own digest for
/// `permit` at the current head.
pub(crate) async fn sign_permit(
    chain: &Chain,
    signer: &PrivateKeySigner,
    permit: TradingPolicy::Permit,
) -> Result<Bytes> {
    let digest = chain
        .backstop_policy()
        .authorizationDigest(chain.fixture.backstop_pool, permit.clone())
        .call()
        .await?;
    let signature = Bytes::from(signer.sign_hash_sync(&digest)?.as_bytes());
    Ok((permit, signature).abi_encode_params().into())
}

/// The backstop fixture end to end without the service: a permit signed by the harness key is
/// accepted by the pool for a buy and for the sell back, and the key file the service will
/// read holds that key. Requires `forge` and `anvil`; no database.
#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn backstop_fixture_executes_permits_signed_by_the_harness_key() -> Result<()> {
    let chain = Chain::new().await?;
    let fixture = &chain.fixture;
    let (policy, pool) = (chain.backstop_policy(), chain.backstop_pool());
    let positions = Balances::new(fixture.positions, chain.provider.clone());
    let position_approvals = Approvals::new(fixture.positions, chain.provider.clone());
    let collateral = Approvals::new(fixture.collateral, chain.provider.clone());
    let trader = chain.bob.address();
    chain.impersonate(trader).await?;
    let key: PrivateKeySigner = fs::read_to_string(&chain.backstop_key_file)?.trim().parse()?;
    assert_eq!(key.address(), fixture.backstop_signer);
    assert_eq!(chain.backstop_signer.address(), fixture.backstop_signer);

    // Buy YES with half a unit of collateral at the quoted output; the quote sits near 0.5.
    let amount = U256::from(SHARE / 2);
    let quoted = pool.quoteBuy(0, amount).call().await?;
    assert!(
        quoted > U256::from(SHARE * 9 / 10) && quoted < U256::from(SHARE * 11 / 10),
        "{quoted}"
    );
    let head = chain.provider.get_block_by_number(Default::default()).await?.context("head")?;
    let issued_at = U256::from(head.header.timestamp);
    let generation = policy.generation(fixture.backstop_pool).call().await?;
    assert_eq!(generation, U256::from(1));
    let nonce = pool.nonces(trader).call().await?;
    let buy = TradingPolicy::Permit {
        trader,
        isBuy: true,
        outcome: 0,
        amount,
        minimum: quoted,
        deadline: issued_at + U256::from(30),
        nonce,
        issuedAt: issued_at,
        quotedOutput: quoted,
    };
    // A permit signed by the operator key is not the admitted signer's and is refused.
    let forged = sign_permit(&chain, &chain.signer, buy.clone()).await?;
    assert!(
        pool.buy(0, amount, quoted, buy.deadline, nonce, forged).from(trader).call().await.is_err()
    );
    let authorization = sign_permit(&chain, &chain.backstop_signer, buy.clone()).await?;
    collateral
        .approve(fixture.backstop_pool, amount)
        .from(trader)
        .send()
        .await?
        .get_receipt()
        .await?;
    let before = positions.balanceOf_1(trader, chain.yes).call().await?;
    let receipt = pool
        .buy(0, amount, quoted, buy.deadline, nonce, authorization)
        .from(trader)
        .send()
        .await?
        .get_receipt()
        .await?;
    assert!(receipt.status(), "backstop buy reverted");
    assert_eq!(positions.balanceOf_1(trader, chain.yes).call().await? - before, quoted);
    assert_eq!(pool.nonces(trader).call().await?, nonce + U256::from(1));
    assert_eq!(
        pool.reserve(U256::ZERO).call().await?,
        U256::from(1_000_000_000u64) + amount - quoted
    );

    // Sell the shares back under the next nonce.
    let proceeds = pool.quoteSell(0, quoted).call().await?;
    assert!(proceeds < amount && proceeds > amount * U256::from(9) / U256::from(10), "{proceeds}");
    let head = chain.provider.get_block_by_number(Default::default()).await?.context("head")?;
    let issued_at = U256::from(head.header.timestamp);
    let sell = TradingPolicy::Permit {
        trader,
        isBuy: false,
        outcome: 0,
        amount: quoted,
        minimum: proceeds,
        deadline: issued_at + U256::from(30),
        nonce: nonce + U256::from(1),
        issuedAt: issued_at,
        quotedOutput: proceeds,
    };
    let authorization = sign_permit(&chain, &chain.backstop_signer, sell.clone()).await?;
    position_approvals
        .setApprovalForAll(fixture.backstop_pool, true)
        .from(trader)
        .send()
        .await?
        .get_receipt()
        .await?;
    let receipt = pool
        .sell(0, quoted, proceeds, sell.deadline, sell.nonce, authorization)
        .from(trader)
        .send()
        .await?
        .get_receipt()
        .await?;
    assert!(receipt.status(), "backstop sell reverted");
    assert_eq!(positions.balanceOf_1(trader, chain.yes).call().await?, before);
    assert_eq!(pool.nonces(trader).call().await?, nonce + U256::from(2));
    Ok(())
}

/// Direct Exchange execution of signed quotes through the adapter, without the service.
/// Requires `forge`, `anvil`, and a pinned contract submodules; no database.
#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn signed_quotes_execute_direct_mint_and_merge() -> Result<()> {
    let harness = Chain::new().await?;
    let fixture = &harness.fixture;
    let provider = &harness.provider;
    let exchange = Exchange::new(fixture.exchange, provider.clone());
    let contract = harness.exchange();
    let collateral = Balances::new(fixture.collateral, provider.clone());
    let positions = Balances::new(fixture.positions, provider.clone());
    // Quoting needs no database; the URL only has to pass configuration validation.
    let quotes = QuoteService::new(&harness.config("postgres://unused/unused")?)?;
    let (bob, carla) = (&harness.bob, &harness.carla);
    let (yes, no) = (harness.yes, harness.no);
    let condition = harness.condition;

    // The taker spends 0.6 per share on buys and receives 0.4 per share on sells.
    for (kind, taker_side, maker_side, maker_token, maker_amount, maker_target) in [
        (MatchKind::Complementary, Side::Buy, Side::Sell, yes, 10_000_000, 6_000_000),
        (MatchKind::Mint, Side::Buy, Side::Buy, no, 4_000_000, 10_000_000),
        (MatchKind::Merge, Side::Sell, Side::Sell, no, 10_000_000, 6_000_000),
    ] {
        let (spend, receive) =
            if taker_side == Side::Buy { (6_000_000, 10_000_000) } else { (10_000_000, 4_000_000) };
        let taker = signed_order(
            bob,
            fixture.exchange,
            yes,
            taker_side,
            spend,
            receive,
            harness.next_salt(),
        )?;
        let maker = signed_order(
            carla,
            fixture.exchange,
            maker_token,
            maker_side,
            maker_amount,
            maker_target,
            harness.next_salt(),
        )?;
        // Full signed orders have a stable camelCase wire representation.
        let wire = serde_json::to_value(&taker)?;
        assert!(wire.get("tokenId").is_some());
        assert_eq!(serde_json::from_value::<SignedOrder>(wire)?, taker);
        let block = provider
            .get_block_by_number(Default::default())
            .await?
            .context("missing latest block")?
            .header
            .hash;
        let before_collateral = collateral.balanceOf_0(bob.address()).call().await?;
        let before_positions = positions.balanceOf_1(bob.address(), yes).call().await?;
        let before_maker_collateral = collateral.balanceOf_0(carla.address()).call().await?;
        let before_maker_positions =
            positions.balanceOf_1(carla.address(), maker_token).call().await?;

        // Exercise invalid signature and operator failures through the same adapter.
        if kind == MatchKind::Complementary {
            let mut invalid = taker.clone();
            invalid.signature = carla.sign_hash_sync(&harness.hash(&invalid))?.as_bytes().into();
            assert!(
                exchange
                    .prepare_match(
                        &quotes,
                        condition,
                        invalid,
                        vec![maker.clone()],
                        fixture.operator,
                        block
                    )
                    .await
                    .is_err()
            );
            assert!(
                exchange
                    .prepare_match(
                        &quotes,
                        condition,
                        taker.clone(),
                        vec![maker.clone()],
                        Address::ZERO,
                        block
                    )
                    .await
                    .is_err()
            );
        }
        let prepared = exchange
            .prepare_match(
                &quotes,
                condition,
                taker.clone(),
                vec![maker.clone()],
                fixture.operator,
                block,
            )
            .await?
            .context("no match")?;
        assert_eq!(prepared.plan().makers[0].kind, kind);
        assert_eq!(prepared.plan().makers[0].maker, carla.address());
        assert_eq!(prepared.plan().taker_fill_amount, U256::from(spend));
        assert_eq!(prepared.plan().taker_receive_amount, U256::from(receive));
        // Simulation must not fill orders.
        assert!(!harness.order_status(harness.hash(&taker)).await?.0);
        let receipt = provider
            .send_transaction(
                TransactionRequest::default()
                    .from(prepared.operator())
                    .to(prepared.exchange())
                    .input(prepared.calldata().into()),
            )
            .await?
            .get_receipt()
            .await?;
        assert!(receipt.status());
        assert!(contract.getOrderStatus(harness.hash(&taker)).call().await?.filled);
        assert!(contract.getOrderStatus(harness.hash(&maker)).call().await?.filled);
        let after_collateral = collateral.balanceOf_0(bob.address()).call().await?;
        let after_positions = positions.balanceOf_1(bob.address(), yes).call().await?;
        if taker_side == Side::Buy {
            assert_eq!(before_collateral - after_collateral, U256::from(spend));
            assert_eq!(after_positions - before_positions, U256::from(receive));
        } else {
            assert_eq!(after_collateral - before_collateral, U256::from(receive));
            assert_eq!(before_positions - after_positions, U256::from(spend));
        }
        let after_maker_collateral = collateral.balanceOf_0(carla.address()).call().await?;
        let after_maker_positions =
            positions.balanceOf_1(carla.address(), maker_token).call().await?;
        if maker_side == Side::Buy {
            assert_eq!(before_maker_collateral - after_maker_collateral, U256::from(maker_amount));
            assert_eq!(after_maker_positions - before_maker_positions, U256::from(maker_target));
        } else {
            assert_eq!(after_maker_collateral - before_maker_collateral, U256::from(maker_target));
            assert_eq!(before_maker_positions - after_maker_positions, U256::from(maker_amount));
        }
    }
    Ok(())
}

/// Signing must use the domain of the pinned Exchange, not an earlier Grid deployment.
#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn order_hash_matches_pinned_exchange() -> Result<()> {
    let chain = Chain::new().await?;
    let order = signed_order(
        &chain.bob,
        chain.fixture.exchange,
        chain.yes,
        Side::Buy,
        SHARE,
        2 * SHARE,
        4242,
    )?;
    for order in [order.clone(), chain.as_account(order)?] {
        let abi = ExchangeContract::Order {
            salt: order.salt,
            maker: order.maker,
            signer: order.signer,
            tokenId: order.token_id,
            makerAmount: order.maker_amount,
            takerAmount: order.taker_amount,
            side: ExchangeContract::Side::BUY,
            signatureType: match order.signature_type {
                SignatureType::Eoa => ExchangeContract::SignatureType::EOA,
                SignatureType::Erc1271 => ExchangeContract::SignatureType::ERC1271,
            },
            timestamp: order.timestamp,
            metadata: order.metadata,
            builder: order.builder,
            signature: order.signature.clone(),
        };
        let onchain = chain.exchange().hashOrder(abi).call().await?;
        assert_eq!(order.signing_hash(31337, chain.fixture.exchange), onchain);
    }
    Ok(())
}

/// The deployed account artifact and its key/checker state survive the fixture export.
#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn pinned_account_accepts_exchange_checker_signature() -> Result<()> {
    let chain = Chain::new().await?;
    let code = chain.provider.get_code_at(chain.fixture.account).await?;
    ensure!(code.len() == 23 && code[..3] == [0xef, 1, 0], "account delegation: {code}");
    let implementation = Address::from_slice(&code[3..]);
    ensure!(
        !chain.provider.get_code_at(implementation).await?.is_empty(),
        "missing account implementation"
    );
    let digest = B256::repeat_byte(42);
    let signature = erc1271_signature(&chain.carla, &chain.fixture, digest)?;
    let result = FixtureAccount::new(chain.fixture.account, chain.provider.clone())
        .isValidSignature(digest, signature)
        .from(chain.fixture.exchange)
        .call()
        .await?;
    assert_eq!(result, alloy::primitives::fixed_bytes!("1626ba7e"));
    Ok(())
}
