//! Provider-backed Exchange adapter. ABI types stay at the contract boundary.

use std::{
    collections::HashSet,
    sync::{Mutex, PoisonError},
};

use alloy::{
    eips::BlockId,
    primitives::{Address, B256, Bytes, U256},
    providers::Provider,
    sol_types::SolCall,
};
use book_types::{ConditionId, Module, Plan, RestingOrder, Side, SignedOrder};

use crate::{QuoteError, QuoteService};

mod order;
mod revert;
pub use revert::{Revert, RevertClass};

pub use crate::contracts::market::Exchange as ExchangeContract;
use ExchangeContract::{ExchangeInstance, matchOrdersCall};

/// Failure to validate or simulate a proposed match. Contract reverts retain their data.
#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    /// A provider request failed.
    #[error(transparent)]
    Transport(#[from] alloy::transports::TransportError),
    /// A contract call failed, including signature or execution rejection.
    #[error(transparent)]
    Contract(#[from] alloy::contract::Error),
    /// Matching failed or the quote runtime could not accept work.
    #[error(transparent)]
    Quote(#[from] QuoteError),
    /// Local and deployed signing schemas disagree.
    #[error("Exchange signing hash differs from the local order schema")]
    HashMismatch,
    /// An order has already been fully filled.
    #[error("order {0} is already filled")]
    Filled(B256),
    /// A plan cannot be linked to its original signed orders.
    #[error("plan does not match the supplied signed orders")]
    InvalidPlan,
    /// Trading is paused or maker assets cannot currently cover the order.
    #[error("order is not currently funded and enabled for trading")]
    Unavailable,
}

/// A configured contracts address that differs from what the Exchange reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("contracts.{name} is {configured} but the Exchange reports {actual}")]
pub struct ContractsMismatch {
    /// Wire name of the field.
    pub name: &'static str,
    /// Configured address.
    pub configured: Address,
    /// Address read from the chain.
    pub actual: Address,
}

/// A quote that executed successfully with `eth_call` at one block.
/// This is neither a reservation nor a transaction receipt.
#[derive(Debug)]
pub struct PreparedMatch {
    block: BlockId,
    exchange: Address,
    operator: Address,
    plan: Plan,
    call: matchOrdersCall,
}

impl PreparedMatch {
    /// Block used for order reads and simulation.
    pub fn block(&self) -> BlockId {
        self.block
    }
    /// Required transaction destination.
    pub fn exchange(&self) -> Address {
        self.exchange
    }
    /// Operator used for simulation; the eventual sender must be this address.
    pub fn operator(&self) -> Address {
        self.operator
    }
    /// Proposed amounts, without proof of settlement.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
    /// Encoded `Exchange.matchOrders` call. Revalidate before later submission.
    pub fn calldata(&self) -> Bytes {
        self.call.abi_encode().into()
    }
}

/// A maker asset and its approved available balance at the validation block.
#[derive(Clone, Debug)]
pub(crate) struct MakerAsset {
    /// Collateral token or position manager address.
    pub token: Address,
    /// Position identifier, absent for collateral.
    pub token_id: Option<U256>,
    /// Spendable balance, bounded by allowance where applicable.
    pub available: U256,
}

/// Signed input and chain evidence read together at the caller's validation block.
#[derive(Debug)]
pub(crate) struct ValidatedOrder {
    pub signed: SignedOrder,
    pub resting: RestingOrder,
    pub asset: MakerAsset,
}

/// Exchange state that is constant within one block, read once per admission so that
/// per-order validation only issues the calls that depend on the order itself.
#[derive(Clone, Debug)]
pub struct BlockContext {
    block: BlockId,
    block_hash: B256,
    chain_id: u64,
    paused: bool,
    positions: Address,
    collateral: Address,
    /// Position module (the top byte of a position identifier) this context was built for.
    module: U256,
    /// Address the position manager registers for `module`; zero when it is not registered.
    /// This is the contract `matchOrders` dispatches mint and merge settlements to.
    module_address: Address,
}

impl BlockContext {
    /// Canonical block the evidence was read at.
    pub fn block_hash(&self) -> B256 {
        self.block_hash
    }
    /// Chain the orders are hashed for.
    pub fn chain_id(&self) -> u64 {
        self.chain_id
    }
    /// Whether the Exchange was paused at this block.
    pub fn paused(&self) -> bool {
        self.paused
    }
    /// Position manager address.
    pub fn positions(&self) -> Address {
        self.positions
    }
    /// Collateral token address.
    pub fn collateral(&self) -> Address {
        self.collateral
    }
    /// Registered address of the module this context was built for, if any.
    pub fn module_address(&self) -> Option<Address> {
        (self.module_address != Address::ZERO).then_some(self.module_address)
    }
    /// Asset an order spends: collateral for a buy, the signed position for a sell.
    pub(crate) fn asset_key(&self, order: &SignedOrder) -> (Address, Address, Option<U256>) {
        match order.side {
            Side::Buy => (order.maker, self.collateral, None),
            Side::Sell => (order.maker, self.positions, Some(order.token_id)),
        }
    }
}

/// Exchange contract access, following Relay's provider-generic wrappers.
#[derive(Debug)]
pub struct Exchange<P: Provider> {
    exchange: ExchangeInstance<P>,
    /// Combinatorial conditions already observed as prepared. Preparation is write-once and
    /// never undone on chain, so a `true` read holds for the life of the process; `false` is
    /// never cached.
    prepared: Mutex<HashSet<ConditionId>>,
}

impl<P: Provider> Exchange<P> {
    /// Bind an Exchange proxy to a provider. No signer or background task is created.
    pub fn new(address: Address, provider: P) -> Self {
        Self { exchange: ExchangeInstance::new(address, provider), prepared: Mutex::default() }
    }

    /// Address of the Exchange proxy.
    pub fn address(&self) -> &Address {
        self.exchange.address()
    }

    /// Read the block-constant Exchange state for positions like `token_id` at one canonical
    /// block: pause flag, position manager, collateral token, and the position module. The
    /// three Exchange reads run concurrently; the module read follows the manager address.
    pub async fn block_context(
        &self,
        chain_id: u64,
        block_hash: B256,
        token_id: U256,
    ) -> Result<BlockContext, ExchangeError> {
        let block = BlockId::hash_canonical(block_hash);
        let (paused, positions, collateral) = futures::try_join!(
            async { self.exchange.paused().block(block).call().await },
            async { self.exchange.POSITION_MANAGER().block(block).call().await },
            async { self.exchange.COLLATERAL_TOKEN().block(block).call().await },
        )?;
        let module = token_id >> 248;
        let module_address = self.module_address(positions, module, block).await?;
        Ok(BlockContext {
            block,
            block_hash,
            chain_id,
            paused,
            positions,
            collateral,
            module,
            module_address,
        })
    }

    /// Check `contracts` against what this Exchange reports at the latest block: its own
    /// address, `COLLATERAL_TOKEN()`, `POSITION_MANAGER()`, and the manager's modules 1
    /// through 3. The router and collateral ramps are not referenced by the Exchange and
    /// cannot be checked here. Returns the first mismatch by wire name.
    pub async fn verify_contracts(
        &self,
        contracts: &crate::types::rpc::Contracts,
    ) -> Result<Result<(), ContractsMismatch>, ExchangeError> {
        let block = BlockId::latest();
        let (positions, collateral) = futures::try_join!(
            async { self.exchange.POSITION_MANAGER().block(block).call().await },
            async { self.exchange.COLLATERAL_TOKEN().block(block).call().await },
        )?;
        let (binary, neg_risk, combinatorial) = futures::try_join!(
            self.module_address(positions, U256::from(Module::Binary.id()), block),
            self.module_address(positions, U256::from(Module::NegRisk.id()), block),
            self.module_address(positions, U256::from(Module::Combinatorial.id()), block),
        )?;
        let observed = [
            ("exchange", contracts.exchange, *self.address()),
            ("collateralToken", contracts.collateral_token, collateral),
            ("positionManager", contracts.position_manager, positions),
            ("binaryModule", contracts.binary_module, binary),
            ("negRiskModule", contracts.neg_risk_module, neg_risk),
            ("combinatorialModule", contracts.combinatorial_module, combinatorial),
        ];
        Ok(observed
            .into_iter()
            .find(|(_, configured, actual)| configured != actual)
            .map_or(Ok(()), |(name, configured, actual)| {
                Err(ContractsMismatch { name, configured, actual })
            }))
    }

    /// `PositionManager.moduleById(module)` at `block`; zero when the module is unregistered.
    async fn module_address(
        &self,
        positions: Address,
        module: U256,
        block: BlockId,
    ) -> Result<Address, ExchangeError> {
        use crate::contracts::market::PositionManager;
        let positions = PositionManager::new(positions, self.exchange.provider());
        Ok(positions.moduleById(module).block(block).call().await?)
    }

    /// Whether a combinatorial `condition` is prepared on chain at the context's block.
    ///
    /// Only module 3 conditions need preparation; any other module reports `true` without a
    /// chain call. A `true` answer is cached for the process lifetime because preparation is
    /// permanent; `false` is re-read on every call. The context must have been built for the
    /// condition's module (it supplies the module address `matchOrders` dispatches to); an
    /// unregistered module is [`ExchangeError::Unavailable`], as it is for validation.
    pub async fn condition_prepared(
        &self,
        context: &BlockContext,
        condition: ConditionId,
    ) -> Result<bool, ExchangeError> {
        use crate::contracts::market::CombinatorialModule;
        if condition.module() != Some(Module::Combinatorial) {
            return Ok(true);
        }
        if self.prepared.lock().unwrap_or_else(PoisonError::into_inner).contains(&condition) {
            return Ok(true);
        }
        let Some(address) = context.module_address() else {
            return Err(ExchangeError::Unavailable);
        };
        let module = CombinatorialModule::new(address, self.exchange.provider());
        let prepared = module.isConditionPrepared(condition.0).block(context.block).call().await?;
        if prepared {
            self.prepared.lock().unwrap_or_else(PoisonError::into_inner).insert(condition);
        }
        Ok(prepared)
    }

    /// Validate an order and its currently available assets at one canonical block.
    /// Asset checks do not reserve funds across this maker's other orders.
    pub async fn validate_order(
        &self,
        order: &SignedOrder,
        chain_id: u64,
        block_hash: B256,
    ) -> Result<RestingOrder, ExchangeError> {
        let context = self.block_context(chain_id, block_hash, order.token_id).await?;
        Ok(self.validate(order.clone(), &context).await?.resting)
    }

    /// Retain validation evidence for quoting, simulation, and durable reservation checks.
    ///
    /// The order's hash, fill status, signature validation, balance, and approval are read
    /// concurrently at the context's block. A filled order reports [`ExchangeError::Filled`]
    /// even though `validateOrder` also reverts for it, so callers can close it as matched
    /// rather than invalid.
    pub(crate) async fn validate(
        &self,
        signed: SignedOrder,
        context: &BlockContext,
    ) -> Result<ValidatedOrder, ExchangeError> {
        if context.paused {
            return Err(ExchangeError::Unavailable);
        }
        let module_address = if signed.token_id >> 248 == context.module {
            context.module_address
        } else {
            self.module_address(context.positions, signed.token_id >> 248, context.block).await?
        };
        if module_address == Address::ZERO {
            return Err(ExchangeError::Unavailable);
        }
        let block = context.block;
        let abi = order::contract_order(&signed);
        let projection = signed.projection(context.chain_id, *self.address());
        let (hash, status, validation, asset) = futures::join!(
            async { self.exchange.hashOrder(abi.clone()).block(block).call().await },
            async { self.exchange.getOrderStatus(projection.id).block(block).call().await },
            // Going through Exchange preserves msg.sender for ERC-1271 account validation.
            async { self.exchange.validateOrder(abi.clone()).block(block).call().await },
            self.maker_asset(&signed, context),
        );
        if hash? != projection.id {
            return Err(ExchangeError::HashMismatch);
        }
        // `validateOrder` reverts with `OrderAlreadyFilled` for a filled order, which would
        // otherwise be indistinguishable from a bad signature: the fill state wins.
        let status = status?;
        if status.filled {
            return Err(ExchangeError::Filled(projection.id));
        }
        validation?;
        let asset = asset?;
        let remaining = if status.remaining.is_zero() {
            signed.maker_amount
        } else {
            U256::from(status.remaining)
        };
        if asset.available < remaining {
            return Err(ExchangeError::Unavailable);
        }
        Ok(ValidatedOrder { signed, resting: RestingOrder { order: projection, remaining }, asset })
    }

    /// Read balance and approval concurrently, once for both admission and reservations.
    async fn maker_asset(
        &self,
        order: &SignedOrder,
        context: &BlockContext,
    ) -> Result<MakerAsset, ExchangeError> {
        use crate::contracts::market::{CollateralToken, PositionManager};
        let block = context.block;
        match order.side {
            Side::Buy => {
                let token = context.collateral;
                let collateral = CollateralToken::new(token, self.exchange.provider());
                let (balance, allowance) = futures::try_join!(
                    async { collateral.balanceOf(order.maker).block(block).call().await },
                    async {
                        collateral.allowance(order.maker, *self.address()).block(block).call().await
                    },
                )?;
                Ok(MakerAsset { token, token_id: None, available: balance.min(allowance) })
            }
            Side::Sell => {
                let token = context.positions;
                let positions = PositionManager::new(token, self.exchange.provider());
                let (balance, approved) = futures::try_join!(
                    async {
                        positions.balanceOf(order.maker, order.token_id).block(block).call().await
                    },
                    async {
                        positions
                            .isApprovedForAll(order.maker, *self.address())
                            .block(block)
                            .call()
                            .await
                    },
                )?;
                Ok(MakerAsset {
                    token,
                    token_id: Some(order.token_id),
                    available: if approved { balance } else { U256::ZERO },
                })
            }
        }
    }

    /// Validate signed inputs, quote, and simulate the exact match from an explicit operator.
    /// All state-dependent calls use the same canonical block hash. No transaction is sent.
    pub async fn prepare_match(
        &self,
        quotes: &QuoteService,
        condition: ConditionId,
        taker: SignedOrder,
        makers: Vec<SignedOrder>,
        operator: Address,
        block_hash: B256,
    ) -> Result<Option<PreparedMatch>, ExchangeError> {
        // Reject excessive work before making any chain requests.
        if makers.len() > quotes.max_live_orders() {
            return Err(QuoteError::InvalidInput("Too many maker orders".into()).into());
        }
        let chain_id = self.exchange.provider().get_chain_id().await?;
        let context = self.block_context(chain_id, block_hash, taker.token_id).await?;
        let taker = self.validate(taker, &context).await?;
        let mut valid = Vec::with_capacity(makers.len());
        for maker in makers {
            valid.push(self.validate(maker, &context).await?);
        }
        self.prepare_validated_match(quotes, condition, &taker, &valid, operator, block_hash).await
    }

    /// Quote and simulate inputs already validated together at this canonical block.
    pub(crate) async fn prepare_validated_match(
        &self,
        quotes: &QuoteService,
        condition: ConditionId,
        taker: &ValidatedOrder,
        makers: &[ValidatedOrder],
        operator: Address,
        block_hash: B256,
    ) -> Result<Option<PreparedMatch>, ExchangeError> {
        let projections = makers.iter().map(|maker| maker.resting.clone()).collect();
        let Some(plan) =
            quotes.quote(condition.as_engine_id(), projections, taker.resting.clone()).await?
        else {
            return Ok(None);
        };
        let prepared = self.prepare(plan, taker, makers, operator, block_hash)?;
        self.simulate(&prepared).await?;
        Ok(Some(prepared))
    }

    /// Link a quoted plan to its signed orders and encode the `matchOrders` call locally.
    /// The result is not simulated; see [`Self::simulate`].
    pub(crate) fn prepare(
        &self,
        plan: Plan,
        taker: &ValidatedOrder,
        makers: &[ValidatedOrder],
        operator: Address,
        block_hash: B256,
    ) -> Result<PreparedMatch, ExchangeError> {
        let call = order::match_call(&plan, taker, makers)?;
        let block = BlockId::hash_canonical(block_hash);
        Ok(PreparedMatch { block, exchange: *self.address(), operator, plan, call })
    }

    /// Simulate a prepared plan with `eth_call` from its operator at its canonical block.
    /// Succeeds only when the Exchange would accept the exact `matchOrders` call.
    pub(crate) async fn simulate(&self, prepared: &PreparedMatch) -> Result<(), ExchangeError> {
        let call = &prepared.call;
        self.exchange
            .matchOrders(
                call.takerOrder.clone(),
                call.makerOrders.clone(),
                call.makerFillAmounts.clone(),
                call.makerFeeAmounts.clone(),
                call.takerAmounts.clone(),
            )
            .from(prepared.operator)
            .block(prepared.block)
            .call()
            .await?;
        Ok(())
    }
}
