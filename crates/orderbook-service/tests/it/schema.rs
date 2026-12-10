//! The published TypeScript wire fixtures are the protocol contract.

use book_service::{rpc::OrderBookApiServer, types::rpc::*};
use jsonrpsee::{core::RpcResult, server::ServerBuilder};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

/// Every method of the protocol, by its unprefixed name.
const METHODS: [&str; 12] = [
    "submitOrder",
    "getOrder",
    "getOrders",
    "getTrades",
    "getBook",
    "getCandles",
    "getSummaries",
    "cancelOrders",
    "cancelMarket",
    "cancelAll",
    "getCapabilities",
    "health",
];

/// Rust extensions with their own fixture files, as `orderbook_<method>.<variant>.*`. A
/// variant falls back to the base file for any method or direction it does not override,
/// so `getBook.backstop` reuses the base request.
const VARIANTS: [(&str, &[&str]); 2] =
    [("backstop", &["submitOrder", "getBook"]), ("diagnostics", &["health"])];

fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/orderbook")
}

fn fixture_path(name: &str) -> std::path::PathBuf {
    fixtures().join(format!("orderbook_{name}.json"))
}

fn fixture(method: &str, direction: &str) -> Value {
    variant_fixture(method, None, direction)
}

fn variant_fixture(method: &str, variant: Option<&str>, direction: &str) -> Value {
    let path = variant
        .map(|variant| fixture_path(&format!("{method}.{variant}.{direction}")))
        .filter(|path| path.exists())
        .unwrap_or_else(|| fixture_path(&format!("{method}.{direction}")));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

// Only a wire-contract fixture server. It has no matching or settlement behavior.
struct FixtureApi {
    variant: Option<&'static str>,
}

impl FixtureApi {
    fn reply<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        parameters: P,
    ) -> RpcResult<R> {
        assert_eq!(
            json!([parameters]),
            variant_fixture(method, self.variant, "request")["params"],
            "{method} {:?}",
            self.variant
        );
        Ok(self.response(method))
    }

    fn response<R: DeserializeOwned>(&self, method: &str) -> R {
        serde_json::from_value(variant_fixture(method, self.variant, "response")["result"].clone())
            .unwrap()
    }
}

#[jsonrpsee::core::async_trait]
impl OrderBookApiServer for FixtureApi {
    async fn submit_order(
        &self,
        parameters: SubmitOrderParameters,
    ) -> RpcResult<SubmitOrderResponse> {
        self.reply("submitOrder", parameters)
    }
    async fn get_order(&self, parameters: GetOrderParameters) -> RpcResult<GetOrderResponse> {
        self.reply("getOrder", parameters)
    }
    async fn get_orders(&self, parameters: GetOrdersParameters) -> RpcResult<GetOrdersResponse> {
        self.reply("getOrders", parameters)
    }
    async fn get_trades(&self, parameters: GetTradesParameters) -> RpcResult<GetTradesResponse> {
        self.reply("getTrades", parameters)
    }
    async fn get_book(&self, parameters: GetBookParameters) -> RpcResult<GetBookResponse> {
        self.reply("getBook", parameters)
    }
    async fn get_candles(&self, parameters: GetCandlesParameters) -> RpcResult<GetCandlesResponse> {
        self.reply("getCandles", parameters)
    }
    async fn get_summaries(
        &self,
        parameters: GetSummariesParameters,
    ) -> RpcResult<GetSummariesResponse> {
        self.reply("getSummaries", parameters)
    }
    async fn cancel_orders(
        &self,
        parameters: CancelOrdersParameters,
    ) -> RpcResult<CancelOrdersResponse> {
        self.reply("cancelOrders", parameters)
    }
    async fn cancel_market(
        &self,
        parameters: CancelMarketParameters,
    ) -> RpcResult<CancelMarketResponse> {
        self.reply("cancelMarket", parameters)
    }
    async fn cancel_all(&self, parameters: CancelAllParameters) -> RpcResult<CancelAllResponse> {
        self.reply("cancelAll", parameters)
    }
    async fn get_capabilities(
        &self,
        chain_ids: Option<Vec<u64>>,
    ) -> RpcResult<GetCapabilitiesResponse> {
        self.reply("getCapabilities", chain_ids)
    }
    async fn health(&self) -> RpcResult<Health> {
        assert!(variant_fixture("health", self.variant, "request").get("params").is_none());
        Ok(self.response("health"))
    }
}

/// Dispatch every `methods` request fixture of `variant` through the generated server and
/// compare the complete response with the response fixture.
async fn dispatch(variant: Option<&'static str>, methods: &[&str]) {
    let module = FixtureApi { variant }.into_rpc();
    for method in methods {
        let request = variant_fixture(method, variant, "request");
        let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
        let response: Value = serde_json::from_str(response.get()).unwrap();
        assert_eq!(response, variant_fixture(method, variant, "response"), "{method} {variant:?}");
    }
}

/// Send the `submitOrder` request fixture of `variant` through the generated client against
/// a fixture server and compare the typed response with the response fixture.
async fn client_round_trip(variant: Option<&'static str>) {
    let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let server = server.start(FixtureApi { variant }.into_rpc());
    let client = jsonrpsee::http_client::HttpClientBuilder::default()
        .build(format!("http://{address}"))
        .unwrap();
    let parameters = serde_json::from_value(
        variant_fixture("submitOrder", variant, "request")["params"][0].clone(),
    )
    .unwrap();
    let response =
        book_service::rpc::OrderBookApiClient::submit_order(&client, parameters).await.unwrap();
    assert_eq!(
        json!(response),
        variant_fixture("submitOrder", variant, "response")["result"],
        "{variant:?}"
    );
    use book_service::rpc::OrderBookApiClient;
    let capabilities = client.get_capabilities(Some(vec![31337])).await.unwrap();
    assert_eq!(json!(capabilities), fixture("getCapabilities", "response")["result"]);
    let health = client.health().await.unwrap();
    assert_eq!(json!(health), variant_fixture("health", variant, "response")["result"]);
    server.stop().unwrap();
    server.stopped().await;
}

#[tokio::test]
async fn typescript_fixtures_match_rust_rpc_dispatch_and_wire_types() {
    // Exercise jsonrpsee's generated method names, parameter parsing, and response serialization.
    dispatch(None, &METHODS).await;

    // The generated client must send the same positional parameters as the TS client.
    client_round_trip(None).await;
}

/// Every base request fixture copied from the TypeScript package is a method dispatched
/// above, so a method added upstream fails here until Rust serves it.
#[test]
fn every_fixture_is_dispatched() {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(fixtures()).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(stem) = name.strip_prefix("orderbook_").and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        let parts: Vec<_> = stem.split('.').collect();
        match parts.as_slice() {
            [method, "request" | "response"] => found.push((*method).to_owned()),
            [method, variant, "request" | "response"] => assert!(
                VARIANTS.iter().any(|(name, methods)| name == variant && methods.contains(method)),
                "{name} is not a registered variant"
            ),
            _ => panic!("unexpected fixture {name}"),
        }
    }
    found.sort();
    found.dedup();
    let mut served: Vec<_> = METHODS.into_iter().map(str::to_owned).collect();
    served.sort();
    assert_eq!(found, served);
}

/// The Rust-only variants: the optional `backstop` request and response fields, whose every
/// permit and pool depth field round-trips through the Rust types, and the `diagnostics`
/// extension of `health`. The base fixtures stay free of them, and the TS decoder strips
/// what its schema does not name.
#[tokio::test]
async fn rust_extension_fixtures_match_rust_rpc_dispatch_and_wire_types() {
    for (variant, methods) in VARIANTS {
        dispatch(Some(variant), methods).await;
    }
    client_round_trip(Some("backstop")).await;

    let request = variant_fixture("submitOrder", Some("backstop"), "request");
    assert_eq!(request["params"][0]["orderType"], "fak");
    assert_eq!(request["params"][0]["backstop"]["slippageBps"], 50);
    let response = variant_fixture("submitOrder", Some("backstop"), "response");
    let permit: BackstopQuote =
        serde_json::from_value(response["result"]["backstop"].clone()).unwrap();
    let remaining: alloy::primitives::U256 =
        response["result"]["entry"]["remaining"].as_str().unwrap().parse().unwrap();
    assert_eq!(permit.amount, remaining, "the permit covers the cancelled remainder");
    assert!(permit.minimum_output <= permit.quoted_output);
    assert!(permit.deadline > permit.issued_at);
    assert_eq!(permit.authorization.len(), 448, "abi.encode(Permit, 65-byte signature)");
    let book = variant_fixture("getBook", Some("backstop"), "response");
    let depth: BackstopDepth = serde_json::from_value(book["result"]["backstop"].clone()).unwrap();
    assert!(depth.yes.ask > depth.yes.bid && depth.no.ask > depth.no.bid);
    assert_eq!(depth.pool, permit.pool);

    for method in ["submitOrder", "getBook"] {
        assert!(fixture(method, "response")["result"].get("backstop").is_none(), "{method}");
    }
    assert!(fixture("submitOrder", "request")["params"][0].get("backstop").is_none());

    let mut health = variant_fixture("health", Some("diagnostics"), "response");
    let diagnostics: HealthDiagnostics =
        serde_json::from_value(health["result"]["diagnostics"].take()).unwrap();
    assert!(diagnostics.backstop.enabled);
    health["result"].as_object_mut().unwrap().remove("diagnostics");
    assert_eq!(health, fixture("health", "response"), "diagnostics is the only extension");
}

/// The trade union: each fixture trade decodes into exactly the variant its `status` names,
/// and the fields the TS schema makes optional stay absent when the fixture omits them.
#[test]
fn trade_fixtures_decode_into_the_status_union() {
    let trades: Vec<Trade> =
        serde_json::from_value(fixture("getTrades", "response")["result"].clone()).unwrap();
    assert_eq!(
        trades.iter().map(Trade::status).collect::<Vec<_>>(),
        [TradeStatus::Confirmed, TradeStatus::Pending]
    );
    assert!(matches!(
        trades[0].settlement,
        TradeSettlement::Confirmed {
            bundle_id: None,
            timestamp: 1_700_000_002,
            transaction_hash: Some(_)
        }
    ));
    assert!(trades[0].backstop.is_some());
    let pending = fixture("getTrades", "response")["result"][1].clone();
    let mut submitted = pending.clone();
    submitted["status"] = json!("submitted");
    assert!(
        serde_json::from_value::<Trade>(submitted.clone()).is_err(),
        "submitted requires bundleId"
    );
    submitted["bundleId"] = json!("0x01");
    let submitted: Trade = serde_json::from_value(submitted).unwrap();
    assert_eq!(submitted.settlement, TradeSettlement::Submitted { bundle_id: "0x01".into() });
}

#[test]
fn typescript_rejection_codes_and_data_match_rust() {
    let errors: Vec<Value> =
        serde_json::from_slice(&std::fs::read(fixtures().join("errors.json")).unwrap()).unwrap();
    for expected in errors {
        let data: RejectionData = serde_json::from_value(expected["data"].clone()).unwrap();
        let response = data.rejection.into_rpc_error(expected["message"].as_str().unwrap());
        assert_eq!(json!(response), expected);
    }
    assert_eq!(NOT_FOUND_CODE, -32001);
}
