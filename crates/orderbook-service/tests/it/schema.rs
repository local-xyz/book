//! The published TypeScript wire fixtures are the protocol contract.

use book_service::{rpc::OrderBookApiServer, types::rpc::*};
use jsonrpsee::{core::RpcResult, server::ServerBuilder};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

/// Behavioural variants with their own fixture files, as `orderbook_<method>.<variant>.*`.
/// A variant falls back to the base file for any method or direction it does not override,
/// so `getBook.backstop` reuses the base request.
const VARIANTS: [(&str, &[&str]); 1] = [("backstop", &["submitOrder", "getBook"])];

fn fixture_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/orderbook")
        .join(format!("orderbook_{name}.json"))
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
        Ok(serde_json::from_value(
            variant_fixture(method, self.variant, "response")["result"].clone(),
        )
        .unwrap())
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
    async fn get_capabilities(&self) -> RpcResult<Capabilities> {
        Ok(serde_json::from_value(fixture("getCapabilities", "response")["result"].clone())
            .unwrap())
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
    server.stop().unwrap();
    server.stopped().await;
}

#[tokio::test]
async fn typescript_fixtures_match_rust_rpc_dispatch_and_wire_types() {
    // Exercise jsonrpsee's generated method names, parameter parsing, and response serialization.
    dispatch(
        None,
        &[
            "submitOrder",
            "getOrder",
            "getOrders",
            "getTrades",
            "getBook",
            "cancelOrders",
            "cancelMarket",
            "cancelAll",
            "getCapabilities",
        ],
    )
    .await;

    // The generated client must send the same positional parameters as the TS client.
    client_round_trip(None).await;
}

/// The backstop fixtures carry the optional `backstop` request and response fields; every
/// field of the permit and of the pool depth round-trips through the Rust types, and the
/// base fixtures stay free of them.
#[tokio::test]
async fn backstop_fixtures_match_rust_rpc_dispatch_and_wire_types() {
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
    let capabilities: Capabilities =
        serde_json::from_value(fixture("getCapabilities", "response")["result"].clone()).unwrap();
    assert_eq!(capabilities.backstop, CapabilitiesBackstop::default());
}

#[test]
fn typescript_rejection_codes_and_data_match_rust() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/orderbook/errors.json");
    let errors: Vec<Value> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for expected in errors {
        let data: RejectionData = serde_json::from_value(expected["data"].clone()).unwrap();
        let response = data.rejection.into_rpc_error(expected["message"].as_str().unwrap());
        assert_eq!(json!(response), expected);
    }
    assert_eq!(NOT_FOUND_CODE, -32001);
}

/// `unprepared` is ahead of the copied TypeScript fixtures (see
/// `tests/fixtures/orderbook/README.md`); it shares the `-32003` admission code and the lowercase
/// wire string of its siblings.
#[test]
fn unprepared_rejection_is_an_admission_code() {
    let response = Rejection::Unprepared.into_rpc_error("condition is not prepared");
    assert_eq!(response.code(), -32003);
    assert_eq!(response.data().map(|data| data.get()), Some(r#"{"rejection":"unprepared"}"#));
    assert_eq!(
        serde_json::from_str::<RejectionData>(r#"{"rejection":"unprepared"}"#).unwrap().rejection,
        Rejection::Unprepared
    );
}
