//! The slice of the on-chain contracts this service talks to, declared by hand.
//!
//! The service is not a general client of these contracts: it reads a few views, submits
//! `matchOrders`, and names the custom error a revert carries. Each block below declares
//! exactly that surface, in the contract's own Solidity, so what the service depends on is
//! visible here and nothing else has to be generated. Error lists are complete for every
//! contract the revert decoder consults, since a revert may carry any of them. No bytecode
//! and no addresses live here; deployments come from configuration and the local stack.
//!
//! The `abi` integration test checks every declaration against the contracts' `forge build`
//! artifacts, so a renamed function, a changed parameter, or an added error fails there
//! rather than at runtime. Solidity enums are declared with their variants because the ABI
//! alone carries them as `uint8`; user-defined value types are declared as their underlying
//! type, which the ABI encodes identically.

/// Market contracts: the exchange, its position token, the settlement modules and the
/// collateral token.
pub mod market {
    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract Exchange {
            #[allow(missing_docs)]
            enum Side { BUY, SELL }
            /// Signature types in the pinned Exchange: EOA = 0, ERC1271 = 1.
            #[allow(missing_docs)]
            enum SignatureType { EOA, ERC1271 }

            struct Order {
                uint256 salt;
                address maker;
                address signer;
                uint256 tokenId;
                uint256 makerAmount;
                uint256 takerAmount;
                Side side;
                SignatureType signatureType;
                uint256 timestamp;
                bytes32 metadata;
                bytes32 builder;
                bytes signature;
            }

            struct OrderStatus {
                bool filled;
                uint248 remaining;
            }

            struct TakerAmounts {
                uint256 takerFillAmount;
                uint256 takerReceiveAmount;
                uint256 takerFeeAmount;
            }

            function COLLATERAL_TOKEN() external view returns (address);
            function POSITION_MANAGER() external view returns (address);
            function addOperator(address _operator) external;
            function getOrderStatus(bytes32 orderHash) external view returns (OrderStatus memory status);
            function hashOrder(Order memory order) external view returns (bytes32);
            function isOperator(address _usr) external view returns (bool);
            function matchOrders(
                Order memory takerOrder,
                Order[] memory makerOrders,
                uint256[] memory makerFillAmounts,
                uint256[] memory makerFeeAmounts,
                TakerAmounts memory takerAmounts
            ) external;
            function paused() external view returns (bool);
            function validateOrder(Order memory order) external view;

            error AlreadyInitialized();
            error AssetAccountingMismatch();
            error ComplementaryFillExceedsTakerFill();
            error ExceedsMaxPauseInterval();
            error FeeExceedsMaxRate();
            error FeeExceedsProceeds();
            error InvalidComplement();
            error InvalidInitialization();
            error InvalidSignature();
            error InvalidTokenId();
            error MakingGtRemaining();
            error MaxFeeRateExceedsCeiling();
            error MismatchedArrayLengths();
            error MismatchedTokenIds();
            error NewOwnerIsZeroAddress();
            error NoHandoverRequest();
            error NoMakerOrders();
            error NotCrossing();
            error NotInitializing();
            error NotOperator();
            error OrderAlreadyFilled();
            error Paused();
            error TakerFillMismatch();
            error Unauthorized();
            error UnauthorizedCallContext();
            error UpgradeFailed();
            error UserAlreadyPaused();
            error UserIsPaused();
            error ZeroMakerAmount();
            error ZeroTakerAmount();
        }
    }

    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract PositionManager {
            function balanceOf(address owner, uint256 id) external view returns (uint256 result);
            function isApprovedForAll(address owner, address operator) external view returns (bool result);
            function moduleById(uint256) external view returns (address);

            error AccountBalanceOverflow();
            error AlreadyInitialized();
            error ArrayLengthsMismatch();
            error InsufficientBalance();
            error InvalidInitialization();
            error InvalidModuleId();
            error ModuleAlreadyRegistered();
            error ModuleNotRegistered();
            error NewOwnerIsZeroAddress();
            error NoHandoverRequest();
            error NotInitializing();
            error NotOwnerNorApproved();
            error TransferToNonERC1155ReceiverImplementer();
            error TransferToZeroAddress();
            error Unauthorized();
            error UnauthorizedCallContext();
            error UpgradeFailed();
        }
    }

    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract CollateralToken {
            function allowance(address owner, address spender) external view returns (uint256 result);
            function balanceOf(address owner) external view returns (uint256 result);

            error AllowanceOverflow();
            error AllowanceUnderflow();
            error AlreadyInitialized();
            error ArrayLengthMismatch();
            error ExpiredDeadline();
            error InsufficientAllowance();
            error InsufficientBalance();
            error InvalidAsset();
            error InvalidInitialization();
            error InvalidNonce();
            error InvalidPermit();
            error InvalidSignature();
            error NewOwnerIsZeroAddress();
            error NoHandoverRequest();
            error NotInitializing();
            error OnlyUnpaused();
            error Permit2AllowanceIsFixedAtInfinity();
            error PermitExpired();
            error TotalSupplyOverflow();
            error Unauthorized();
            error UnauthorizedCallContext();
            error UpgradeFailed();
        }
    }

    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract BinaryModule {
            error AlreadyInitialized();
            error ConditionAlreadyResolved();
            error ConditionNotResolved();
            error EventAlreadyPrepared();
            error EventNotPrepared();
            error ExistingPayoutMismatch();
            error IncompatibleImplementation();
            error InvalidArrayLength();
            error InvalidConditionCount();
            error InvalidConditionIndex();
            error InvalidEventId();
            error InvalidFromAddress();
            error InvalidIndexSet();
            error InvalidInitialization();
            error InvalidOutcomeIndex();
            error InvalidResolutionChain();
            error InvalidResults();
            error NewOwnerIsZeroAddress();
            error NoHandoverRequest();
            error NotInitializing();
            error ResolutionIsPaused();
            error ResolverIsPaused();
            error Unauthorized();
            error UnauthorizedCallContext();
            error UpgradeFailed();
        }
    }

    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract NegRiskModule {
            error AlreadyInitialized();
            error ConditionAlreadyResolved();
            error ConditionNotResolved();
            error EventAlreadyPrepared();
            error EventNotPrepared();
            error ExistingPayoutMismatch();
            error IncompatibleImplementation();
            error InvalidArrayLength();
            error InvalidConditionCount();
            error InvalidConditionIndex();
            error InvalidEventId();
            error InvalidFromAddress();
            error InvalidIndexSet();
            error InvalidInitialization();
            error InvalidOutcomeIndex();
            error InvalidResolutionChain();
            error InvalidResults();
            error NewOwnerIsZeroAddress();
            error NoHandoverRequest();
            error NotInitializing();
            error ResolutionIsPaused();
            error ResolverIsPaused();
            error Unauthorized();
            error UnauthorizedCallContext();
            error UpgradeFailed();
        }
    }

    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract CombinatorialModule {
            function isConditionPrepared(bytes31 _conditionId) external view returns (bool);
            function prepareCondition(uint256[] memory _legs) external returns (bytes31 conditionId);

            error AlreadyInitialized();
            error ConditionDefinitionMismatch();
            error ConditionIndexOutOfRange();
            error ConditionNotPrepared();
            error ConflictingConditions();
            error EventAlreadyPresent();
            error IncompatibleImplementation();
            error InvalidArrayLength();
            error InvalidBinaryEventPartition();
            error InvalidConditionModule();
            error InvalidConditionSet();
            error InvalidInitialization();
            error InvalidNegRiskEvent();
            error InvalidOutcomeIndex();
            error MarketAlreadyPresent();
            error NegRiskNoLegRequired();
            error NewOwnerIsZeroAddress();
            error NoHandoverRequest();
            error NonCanonicalInput();
            error NotInitializing();
            error PositionNotCompressible();
            error PositionNotRedeemable();
            error SingleConditionRequired();
            error Unauthorized();
            error UnauthorizedCallContext();
            error UpgradeFailed();
        }
    }
}

/// LMSR backstop contracts: the binary pool and the policy that gates its trades.
// The generated instance methods take one argument per Solidity parameter; `tradeDigest` has
// seven.
#[allow(clippy::too_many_arguments)]
pub mod lmsr {
    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract BinaryLmsr {
            function admission() external view returns (address);
            function bWad() external view returns (uint256);
            function buy(
                uint8 outcome,
                uint256 amount,
                uint256 minShares,
                uint256 deadline,
                uint256 nonce,
                bytes memory authorization
            ) external returns (uint256 output);
            function close() external;
            function conditionId() external view returns (bytes31);
            function cutoff() external view returns (uint256);
            function guardian() external view returns (address);
            function nonces(address) external view returns (uint256);
            function owner() external view returns (address);
            function paused() external view returns (bool);
            function policyEpoch() external view returns (uint256);
            function policySigner() external view returns (address);
            function quoteBuy(uint8 outcome, uint256 amount) external view returns (uint256);
            function quoteSell(uint8 outcome, uint256 amount) external view returns (uint256);
            function reserve(uint256 outcome) external view returns (uint256);
            function sell(
                uint8 outcome,
                uint256 amount,
                uint256 minCollateral,
                uint256 deadline,
                uint256 nonce,
                bytes memory authorization
            ) external returns (uint256 output);
            function tradeDigest(
                address trader,
                bool isBuy,
                uint8 outcome,
                uint256 amount,
                uint256 minimum,
                uint256 deadline,
                uint256 nonce
            ) external view returns (bytes32);

            error AlreadyFunded();
            error DeadlineExpired();
            error DeadlineTooLong();
            error InvalidAuthorization();
            error InvalidCondition();
            error InvalidInput();
            error InvalidNonce();
            error MarketClosed();
            error MarketStillOpen();
            error NotFunded();
            error NumericalLimits();
            error Paused();
            error PoolNotPaused();
            error Reentrancy();
            error SettlementMismatch();
            error SlippageExceeded();
            error Unauthorized();
        }
    }

    alloy::sol! {
        #[sol(rpc)]
        #[derive(Debug, PartialEq, Eq)]
        contract TradingPolicy {
            /// The trade a policy signature authorizes; `abi.encode(Permit, signature)` is the
            /// `authorization` the pool forwards to `isValidSignature`.
            struct Permit {
                address trader;
                bool isBuy;
                uint8 outcome;
                uint256 amount;
                uint256 minimum;
                uint256 deadline;
                uint256 nonce;
                uint256 issuedAt;
                uint256 quotedOutput;
            }

            /// Admission settings of one pool.
            struct Settings {
                uint8 kind;
                address binaryResolver;
                address negRiskResolver;
                address signer;
                uint32 maxLifetime;
                uint16 maxSlippageBps;
                uint256 maxAmount;
            }

            function authorizationDigest(address pool, Permit memory ticket) external view returns (bytes32);
            function checkMarket(address pool) external view;
            function generation(address) external view returns (uint256);
            function settings(address pool) external view returns (Settings memory);
            function stop(address pool) external;

            error AdmissionMismatch();
            error CutoffReached();
            error InvalidLifetime();
            error InvalidMarketKind();
            error InvalidMaxAmount();
            error InvalidSigner();
            error InvalidSlippage();
            error MarketNotReady();
            error PolicyNotReady();
            error PolicySignerMismatch();
            error PoolClosed();
            error PoolNotPaused();
            error Unauthorized();
        }
    }
}
