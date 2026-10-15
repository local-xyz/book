// SPDX-License-Identifier: MIT
pragma solidity 0.8.34;

import { ConditionId, EventId, PositionId } from "@polymarket-v2/src/libraries/Ids.sol";
import { BinaryLmsr } from "lmsr/BinaryLmsr.sol";
import { TradingPolicy } from "lmsr/TradingPolicy.sol";
import { MarketKinds } from "lmsr/libraries/MarketKinds.sol";

import { BaseExchangeTest } from "@polymarket-v2/src/exchange/test/BaseExchangeTest.sol";

/// Interface for the account bytecode built from Relay's pinned source revision.
interface GridAccount {
    enum KeyType { P256, WebAuthnP256, Secp256k1, External }
    struct Key { uint40 expiry; KeyType keyType; bool isSuperAdmin; bytes publicKey; }
    function authorize(Key memory key) external returns (bytes32);
    function setSignatureCheckerApproval(bytes32 keyHash, address checker, bool approved) external;
}

/// Export the existing real-contract fixture for the Rust Anvil integration test.
///
/// Besides the binary condition `BaseExchangeTest` creates, the export derives a three-candidate
/// negative-risk event (candidates 0..2 plus "Other" at index 3), prepares one combinatorial
/// condition over the binary YES and candidate 0 YES, and computes one single-leg combinatorial
/// condition that is deliberately left unprepared.
///
/// For the LMSR backstop it also deploys one `TradingPolicy` and one managed `BinaryLmsr` on the
/// binary condition, admitted and funded the way `deploy/DeployLmsr.s.sol` does it, with the
/// policy permit signer set to a fixed, publicly known Anvil key the Rust harness also holds.
contract GridExchangeFixture is BaseExchangeTest {
    uint256 internal constant NEG_RISK_ARITY = 3;
    uint256 internal constant FUNDING = 1_000_000_000;

    /// Anvil default account 8 (`0xdbda…67b97`): signs policy permits. Distinct from the operator
    /// (`admin`) and from every trader so a misrouted signature cannot pass by accident.
    address internal constant BACKSTOP_SIGNER = 0x23618e81E3f5cdF7f54C3d65f7FBc0aBf5B21E8f;
    /// Exclusive trading cutoff of the pool, 2100-01-01T00:00:00Z: past any wall clock the Anvil
    /// node will run under.
    uint256 internal constant BACKSTOP_CUTOFF = 4_102_444_800;
    /// Seed collateral: 1,000 six-decimal units, so `b ≈ 1,442.7` and one-share quotes sit near 0.5.
    uint256 internal constant BACKSTOP_SEED = 1_000_000_000;
    /// Permit terms admitted on the policy: the maximum lifetime, 1% slippage, and the pool's own
    /// input cap (`MAX_TRADE_AMOUNT`, 1e12).
    uint32 internal constant BACKSTOP_MAX_LIFETIME = 60;
    uint16 internal constant BACKSTOP_MAX_SLIPPAGE_BPS = 100;
    uint256 internal constant BACKSTOP_MAX_AMOUNT = 1e12;
    bytes32 internal constant BACKSTOP_METADATA = keccak256("grid fixture: binary LMSR backstop on the test question");

    // Derived in `test_export`; kept in storage so the export stays within the stack limit.
    address internal account;
    bytes32 internal keyHash;
    EventId internal eventId;
    ConditionId internal comboPrepared;
    ConditionId internal comboUnprepared;
    PositionId[] internal comboUnpreparedLegs;
    TradingPolicy internal backstopPolicy;
    BinaryLmsr internal backstopPool;
    /// Owns the pool: seeds it, may pause and resume it, receives its inventory when it closes.
    address internal backstopFunder;
    /// May pause the pool and stop it on the policy; cannot resume.
    address internal backstopGuardian;

    // Deploy in the export call so dumpState includes every deployed account.
    function setUp() public override { }

    function test_export() public {
        super.setUp();
        _deployGridAccount();
        address[3] memory traders = [bob, carla, account];
        for (uint256 i = 0; i < traders.length; i++) {
            dealCollateralAndApprove(traders[i], address(exchange), FUNDING);
            dealOutcomeTokensAndApprove(traders[i], address(exchange), FUNDING);
        }

        // Negative risk: `getEventId` is a view, nothing registers the event on chain.
        eventId = positions.negRiskModule.getEventId(NEG_RISK_ARITY, "grid fixture neg risk event");
        for (uint256 i = 0; i < traders.length; i++) {
            _dealNegRisk(traders[i], FUNDING);
        }

        // Combinatorial, prepared: legs must ascend by position identifier.
        PositionId[] memory legs = new PositionId[](2);
        PositionId a = PositionId.wrap(yes);
        PositionId b = eventId.computeConditionId(0).computePositionId(0);
        (legs[0], legs[1]) = PositionId.unwrap(a) < PositionId.unwrap(b) ? (a, b) : (b, a);
        comboPrepared = combinatorialModule.prepareCondition(legs);
        for (uint256 i = 0; i < traders.length; i++) {
            _dealCombinatorialTokens(traders[i], address(exchange), comboPrepared, FUNDING);
        }

        // Combinatorial, unprepared: a single leg on the binary NO. Computed, never prepared.
        comboUnpreparedLegs.push(PositionId.wrap(no));
        comboUnprepared = combinatorialModule.getConditionId(comboUnpreparedLegs);

        _deployBackstop();
        _export();
    }

    /// Deploy the policy and one managed `BinaryLmsr` on the binary condition the way
    /// `DeployLmsr.execute` opens a pool: the pool is constructed with the policy as its signer,
    /// then the funder pauses it, admits it on the policy, installs the permanent admission hook,
    /// resumes it, verifies `checkMarket`, and seeds it. `oracle` already holds the resolver role on
    /// the binary module (`BaseExchangeTest.setUp`), so it is the admitted binary resolver.
    function _deployBackstop() internal {
        backstopFunder = makeAddr("backstopFunder");
        backstopGuardian = makeAddr("backstopGuardian");
        backstopPolicy = new TradingPolicy();
        backstopPool = new BinaryLmsr(
            address(positions.manager),
            bytes31(conditionId),
            BACKSTOP_CUTOFF,
            backstopFunder,
            backstopGuardian,
            address(backstopPolicy),
            BACKSTOP_METADATA
        );
        dealCollateralAndApprove(backstopFunder, address(backstopPool), BACKSTOP_SEED);

        vm.startPrank(backstopFunder);
        backstopPool.setPaused(true);
        // Already the constructor's signer; re-asserting it keeps the sequence explicit.
        backstopPool.setPolicySigner(address(backstopPolicy));
        backstopPolicy.admit(
            address(backstopPool),
            TradingPolicy.Settings({
                kind: MarketKinds.BINARY,
                binaryResolver: oracle,
                negRiskResolver: address(0),
                signer: BACKSTOP_SIGNER,
                maxLifetime: BACKSTOP_MAX_LIFETIME,
                maxSlippageBps: BACKSTOP_MAX_SLIPPAGE_BPS,
                maxAmount: BACKSTOP_MAX_AMOUNT
            })
        );
        backstopPool.setAdmission(address(backstopPolicy));
        backstopPool.setPaused(false);
        // A misconfigured admission fails here, at fixture time, not in a Rust test.
        backstopPolicy.checkMarket(address(backstopPool));
        backstopPool.fund(BACKSTOP_SEED);
        vm.stopPrank();

        // The pool holds the seeded YES/NO inventory and quotes a whole share near 0.5.
        require(backstopPool.reserve(0) == BACKSTOP_SEED && backstopPool.reserve(1) == BACKSTOP_SEED, "reserves");
        require(positions.manager.balanceOf(address(backstopPool), yes) == BACKSTOP_SEED, "pool YES inventory");
        require(positions.manager.balanceOf(address(backstopPool), no) == BACKSTOP_SEED, "pool NO inventory");
        uint256 shares = backstopPool.quoteBuy(0, 500_000);
        require(shares > 900_000 && shares < 1_100_000, "one-share quote near 0.5");
        require(backstopPolicy.settings(address(backstopPool)).signer == BACKSTOP_SIGNER, "policy signer");
    }

    /// Use the actual Grid account with a non-superadmin key. Exchange must be an approved checker.
    function _deployGridAccount() internal {
        account = vm.addr(0xA11CE);
        bytes memory creation = abi.encodePacked(
            vm.getCode(vm.envString("BOOK_ACCOUNT_ARTIFACT")), abi.encode(address(0))
        );
        address implementation;
        assembly ("memory-safe") {
            implementation := create(0, add(creation, 0x20), mload(creation))
        }
        require(implementation != address(0), "account deployment failed");
        vm.etch(account, abi.encodePacked(hex"ef0100", address(implementation)));
        vm.startPrank(account);
        keyHash = GridAccount(payable(account)).authorize(GridAccount.Key({
            expiry: 0,
            keyType: GridAccount.KeyType.Secp256k1,
            isSuperAdmin: false,
            publicKey: abi.encode(carla)
        }));
        GridAccount(payable(account)).setSignatureCheckerApproval(keyHash, address(exchange), true);
        vm.stopPrank();
    }

    /// Fund `to` with YES on every condition of the event including Other (`horizontalSplit`)
    /// and with a YES/NO pair on candidate 0 and on Other (`split`), approved for the Exchange,
    /// so complementary, mint, and merge matches are all reachable on both.
    function _dealNegRisk(address to, uint256 amount) internal {
        collateral.usdc.mint(to, 3 * amount);
        vm.startPrank(to);
        collateral.usdc.approve(address(collateral.onramp), 3 * amount);
        collateral.onramp.wrap(address(collateral.usdc), to, 3 * amount);
        collateral.token.approve(address(router), 3 * amount);
        router.horizontalSplit(eventId, amount);
        router.split(eventId.computeConditionId(0), amount);
        router.split(eventId.computeConditionId(NEG_RISK_ARITY), amount);
        positions.manager.setApprovalForAll(address(exchange), true);
        vm.stopPrank();
    }

    function _export() internal {
        string memory dir = vm.envString("BOOK_EXCHANGE_FIXTURE");
        string memory key = "fixture";
        vm.serializeAddress(key, "account", account);
        vm.serializeBytes32(key, "keyHash", keyHash);
        vm.serializeAddress(key, "exchange", address(exchange));
        vm.serializeAddress(key, "operator", admin);
        vm.serializeAddress(key, "collateral", address(collateral.token));
        vm.serializeAddress(key, "positions", address(positions.manager));
        vm.serializeAddress(key, "binaryModule", address(positions.binaryModule));
        vm.serializeAddress(key, "negRiskModule", address(positions.negRiskModule));
        vm.serializeAddress(key, "combinatorialModule", address(combinatorialModule));
        vm.serializeAddress(key, "router", address(router));
        vm.serializeUint(key, "yes", yes);
        vm.serializeUint(key, "no", no);
        vm.serializeBytes32(key, "eventId", bytes32(EventId.unwrap(eventId)));
        vm.serializeUint(
            key, "candidate0Yes", PositionId.unwrap(eventId.computeConditionId(0).computePositionId(0))
        );
        vm.serializeUint(
            key, "otherYes", PositionId.unwrap(eventId.computeConditionId(NEG_RISK_ARITY).computePositionId(0))
        );
        vm.serializeBytes32(key, "comboPrepared", bytes32(ConditionId.unwrap(comboPrepared)));
        vm.serializeBytes32(key, "comboUnprepared", bytes32(ConditionId.unwrap(comboUnprepared)));
        vm.serializeAddress(key, "backstopPolicy", address(backstopPolicy));
        vm.serializeAddress(key, "backstopPool", address(backstopPool));
        vm.serializeAddress(key, "backstopSigner", BACKSTOP_SIGNER);
        vm.serializeAddress(key, "backstopResolver", oracle);
        vm.serializeAddress(key, "backstopFunder", backstopFunder);
        vm.serializeAddress(key, "backstopGuardian", backstopGuardian);
        vm.serializeUint(key, "backstopCutoff", BACKSTOP_CUTOFF);
        bytes32[] memory rawLegs = new bytes32[](comboUnpreparedLegs.length);
        for (uint256 i = 0; i < rawLegs.length; i++) {
            rawLegs[i] = bytes32(PositionId.unwrap(comboUnpreparedLegs[i]));
        }
        string memory json = vm.serializeBytes32(key, "comboUnpreparedLegs", rawLegs);
        vm.writeJson(json, string.concat(dir, "/fixture.json"));
        vm.dumpState(string.concat(dir, "/alloc.json"));
    }
}
