//! Guards the hand-written `sol!` interfaces in `book_service::contracts` against
//! the contracts they describe.
//!
//! Every function and error selector a block declares must exist in the ABI of the matching
//! artifact of a `forge build`: the market contracts under `BOOK_MARKET_ARTIFACTS`, the LMSR
//! contracts under `BOOK_LMSR_ARTIFACTS`. Error lists must also be complete, since the revert
//! decoder names whichever error a revert carries. Skips a group whose variable is unset.

use alloy::json_abi::JsonAbi;
use book_service::contracts::{
    lmsr::{BinaryLmsr, TradingPolicy},
    market::{
        BinaryModule, CollateralToken, CombinatorialModule, Exchange, NegRiskModule,
        PositionManager,
    },
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

/// The function and error selectors of one artifact's ABI.
struct Selectors {
    functions: HashSet<[u8; 4]>,
    errors: HashSet<[u8; 4]>,
}

/// Reads the selectors of `<out>/<name>.sol/<name>.json`.
fn artifact(out: &Path, name: &str) -> Selectors {
    let path = out.join(format!("{name}.sol")).join(format!("{name}.json"));
    let json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .expect("artifact is JSON");
    let abi: JsonAbi = serde_json::from_value(json["abi"].clone()).expect("artifact has an ABI");
    Selectors {
        functions: abi.functions().map(|f| f.selector().0).collect(),
        errors: abi.errors().map(|e| e.selector().0).collect(),
    }
}

fn artifacts(var: &str) -> Option<PathBuf> {
    match std::env::var(var) {
        Ok(out) => Some(PathBuf::from(out)),
        Err(_) => {
            eprintln!("{var} is not set; skipping");
            None
        }
    }
}

fn difference(a: &[[u8; 4]], b: &HashSet<[u8; 4]>) -> Vec<[u8; 4]> {
    a.iter().copied().filter(|s| !b.contains(s)).collect()
}

/// Asserts the block's declared function selectors are in the artifact and its declared
/// errors are exactly the artifact's, naming the block in failures.
macro_rules! assert_declared {
    ($block:ident, $actual:expr, errors = $errors:ident $(, calls = $calls:ident)?) => {{
        let actual: &Selectors = &$actual;
        let mut problems: Vec<String> = Vec::new();
        $(
            let gone = difference($block::$calls::SELECTORS, &actual.functions);
            if !gone.is_empty() { problems.push(format!("functions {gone:02x?} are not in the contract")); }
        )?
        let declared: HashSet<[u8; 4]> = $block::$errors::SELECTORS.iter().copied().collect();
        let gone = difference($block::$errors::SELECTORS, &actual.errors);
        if !gone.is_empty() { problems.push(format!("errors {gone:02x?} are not in the contract")); }
        let undeclared: Vec<_> = actual.errors.iter().filter(|s| !declared.contains(*s)).collect();
        if !undeclared.is_empty() { problems.push(format!("errors {undeclared:02x?} are not declared")); }
        assert!(
            problems.is_empty(),
            "{} disagrees with its contract: {}",
            stringify!($block),
            problems.join("; ")
        );
    }};
}

#[test]
fn market_interfaces_match_the_contracts() {
    let Some(out) = artifacts("BOOK_MARKET_ARTIFACTS") else { return };

    let exchange = artifact(&out, "Exchange");
    assert_declared!(Exchange, exchange, errors = ExchangeErrors, calls = ExchangeCalls);

    let positions = artifact(&out, "PositionManager");
    assert_declared!(
        PositionManager,
        positions,
        errors = PositionManagerErrors,
        calls = PositionManagerCalls
    );

    let collateral = artifact(&out, "CollateralToken");
    assert_declared!(
        CollateralToken,
        collateral,
        errors = CollateralTokenErrors,
        calls = CollateralTokenCalls
    );

    let binary = artifact(&out, "BinaryModule");
    assert_declared!(BinaryModule, binary, errors = BinaryModuleErrors);

    let neg_risk = artifact(&out, "NegRiskModule");
    assert_declared!(NegRiskModule, neg_risk, errors = NegRiskModuleErrors);

    let combinatorial = artifact(&out, "CombinatorialModule");
    assert_declared!(
        CombinatorialModule,
        combinatorial,
        errors = CombinatorialModuleErrors,
        calls = CombinatorialModuleCalls
    );
}

#[test]
fn lmsr_interfaces_match_the_contracts() {
    let Some(out) = artifacts("BOOK_LMSR_ARTIFACTS") else { return };

    let pool = artifact(&out, "BinaryLmsr");
    assert_declared!(BinaryLmsr, pool, errors = BinaryLmsrErrors, calls = BinaryLmsrCalls);

    let policy = artifact(&out, "TradingPolicy");
    assert_declared!(
        TradingPolicy,
        policy,
        errors = TradingPolicyErrors,
        calls = TradingPolicyCalls
    );
}
