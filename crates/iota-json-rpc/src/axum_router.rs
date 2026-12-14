// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    extract::{ConnectInfo, FromRequest, Json, Request as HttpRequest, State},
    response::{IntoResponse, Response},
};
use hyper::HeaderMap;
use iota_json_rpc_api::{
    CLIENT_TARGET_API_VERSION_HEADER, TRANSACTION_EXECUTION_CLIENT_ERROR_CODE,
    TRANSACTION_NOT_FOUND_ERROR_CODE,
};
use iota_traffic_controller::{CheckedClient, SimulationGasReservation, TrafficController};
use iota_types::traffic_control::Weight;
use jsonrpsee::{
    ConnectionId, Extensions, MethodCallback, MethodKind, MethodResponse,
    core::server::Methods,
    types::{
        ErrorObject, Id, InvalidRequest, Params, Request,
        error::{BATCHES_NOT_SUPPORTED_CODE, BATCHES_NOT_SUPPORTED_MSG, ErrorCode},
    },
};
use serde_json::value::RawValue;
use tracing::error;

use crate::{error::Error, logger::Logger, routing_layer::RpcRouter};

pub const MAX_RESPONSE_SIZE: u32 = 2 << 30;
const TOO_MANY_REQUESTS_MSG: &str = "Too many requests";

#[derive(Clone, Debug)]
pub struct JsonRpcService<L> {
    logger: L,

    /// Registered server methods.
    methods: Methods,
    extensions: Extensions,
    rpc_router: RpcRouter,
    traffic_controller: Option<Arc<TrafficController>>,
}

impl<L> JsonRpcService<L> {
    pub fn new(
        methods: Methods,
        rpc_router: RpcRouter,
        logger: L,
        traffic_controller: Option<Arc<TrafficController>>,
        extensions: Extensions,
    ) -> Self {
        Self {
            methods,
            rpc_router,
            logger,
            extensions,
            traffic_controller,
        }
    }
}

/// Reserves gas for one simulation of the request's client. Refused while the
/// client is over its simulation gas limit. `None` when the request has no gas
/// limit: traffic control is off, no simulation gas limit is set, an allow
/// rule serves the client, the node could not resolve the client address, or
/// the extensions carry no checked client.
pub(crate) fn reserve_simulation_gas(
    extensions: &Extensions,
) -> Result<Option<SimulationGasReservation>, Error> {
    let Some(checked_client) = extensions.get::<CheckedClient>() else {
        return Ok(None);
    };
    Ok(checked_client.reserve_simulation_gas()?)
}

impl<L: Logger> JsonRpcService<L> {
    /// The call data of one request. Its extensions are the service's, with
    /// the [`RequestClientIp`] of the request, and the request's checked
    /// client when traffic control is on, so that a simulation method reserves
    /// gas from that client's balance.
    fn call_data(
        &self,
        checked_client: Option<&CheckedClient>,
        request_client: RequestClientIp,
    ) -> CallData<'_, L> {
        let mut extensions = self.extensions.clone();
        extensions.insert(request_client);
        if let Some(checked_client) = checked_client {
            extensions.insert(checked_client.clone());
        }
        CallData {
            logger: &self.logger,
            methods: &self.methods,
            rpc_router: &self.rpc_router,
            extensions,
            max_response_body_size: MAX_RESPONSE_SIZE,
            request_start: self.logger.on_request(),
        }
    }
}

/// Create a response body.
fn from_template<S: Into<axum::body::Body>>(
    status: hyper::StatusCode,
    body: S,
    content_type: &'static str,
) -> Response {
    Response::builder()
        .status(status)
        .header(
            "content-type",
            hyper::header::HeaderValue::from_static(content_type),
        )
        .body(body.into())
        // Parsing `StatusCode` and `HeaderValue` is infallible but
        // parsing body content is not.
        .expect("unable to parse response body for type conversion")
}

/// Create a valid JSON response.
pub(crate) fn ok_response(body: String) -> Response {
    const JSON: &str = "application/json; charset=utf-8";
    from_template(hyper::StatusCode::OK, body, JSON)
}

/// Request extension with the IP address of the client of a request: the
/// client that traffic control checks and charges, or the address of the
/// connection when traffic control resolves none.
#[derive(Clone, Copy, Debug)]
pub struct RequestClientIp(pub IpAddr);

pub async fn json_rpc_handler<L: Logger>(
    ConnectInfo(client_addr): ConnectInfo<SocketAddr>,
    State(service): State<JsonRpcService<L>>,
    request: HttpRequest,
) -> Response {
    let headers = request.headers().clone();
    // Check whether the client may be served before reading the body, so a
    // refused client's body is neither read nor parsed.
    let checked_client = match &service.traffic_controller {
        Some(traffic_controller) => {
            match handle_traffic_req(traffic_controller, client_addr, &headers) {
                Ok(checked_client) => Some(checked_client),
                Err(blocked_response) => return ok_response(blocked_response.into_result()),
            }
        }
        None => None,
    };
    let client = checked_client.as_ref().and_then(CheckedClient::ip);
    let request_client = RequestClientIp(client.unwrap_or(client_addr.ip()));
    let raw_request = match Json::<Box<RawValue>>::from_request(request, &()).await {
        Ok(Json(raw_request)) => raw_request,
        Err(rejection) => {
            // Any body the `Json` extractor rejects (not JSON, no JSON content
            // type, too large, or not fully received) is tallied like a request
            // the node cannot parse.
            if let Some(checked_client) = &checked_client {
                let parse_error =
                    MethodResponse::error(Id::Null, ErrorObject::from(ErrorCode::ParseError));
                handle_traffic_resp(checked_client, &parse_error);
            }
            return rejection.into_response();
        }
    };
    // Get version from header.
    let api_version = headers
        .get(CLIENT_TARGET_API_VERSION_HEADER)
        .and_then(|h| h.to_str().ok());
    let response = process_raw_request(
        &service,
        api_version,
        raw_request.get(),
        checked_client.as_ref(),
        request_client,
    )
    .await;

    ok_response(response.into_result())
}

async fn process_raw_request<L: Logger>(
    service: &JsonRpcService<L>,
    api_version: Option<&str>,
    raw_request: &str,
    checked_client: Option<&CheckedClient>,
    request_client: RequestClientIp,
) -> MethodResponse {
    let response = if let Ok(request) = serde_json::from_str::<Request>(raw_request) {
        process_request(
            request,
            api_version,
            service.call_data(checked_client, request_client),
        )
        .await
    } else if let Ok(_batch) = serde_json::from_str::<Vec<&RawValue>>(raw_request) {
        MethodResponse::error(
            Id::Null,
            ErrorObject::borrowed(BATCHES_NOT_SUPPORTED_CODE, BATCHES_NOT_SUPPORTED_MSG, None),
        )
    } else {
        let (id, code) = prepare_error(raw_request);
        MethodResponse::error(id, ErrorObject::from(code))
    };
    // A request the node cannot parse is tallied like any other request, so
    // that a client cannot send malformed requests without a limit.
    if let Some(checked_client) = checked_client {
        handle_traffic_resp(checked_client, &response);
    }
    response
}

/// The client to tally a request that arrived from `client_addr` with
/// `headers` through, or the response to send when the node refuses the
/// request: because the traffic controller refuses it, or because a forwarder
/// sent an entry that is not valid UTF-8.
fn handle_traffic_req(
    traffic_controller: &TrafficController,
    client_addr: SocketAddr,
    headers: &HeaderMap,
) -> Result<CheckedClient, MethodResponse> {
    let resolution = traffic_controller.resolve_client(Some(client_addr.ip()), headers);
    if resolution.status().should_refuse_request() {
        if !resolution.status().is_logged_at_a_limited_rate() {
            error!("{}", resolution.status());
        }
        let err_obj = ErrorObject::owned(
            ErrorCode::InvalidRequest.code(),
            resolution.status().to_string(),
            None::<()>,
        );
        return Err(MethodResponse::error(Id::Null, err_obj));
    }
    traffic_controller
        .check_resolved_client(&resolution)
        .map_err(|_| {
            let err_obj =
                ErrorObject::borrowed(ErrorCode::ServerIsBusy.code(), TOO_MANY_REQUESTS_MSG, None);
            MethodResponse::error(Id::Null, err_obj)
        })
}

/// Tallies the request, unless an allow rule serves its client, or dry run
/// serves a request that the node would refuse.
fn handle_traffic_resp(checked_client: &CheckedClient, response: &MethodResponse) {
    let error = response.as_error_code().map(ErrorCode::from);
    checked_client.tally(
        // For now, count everything as spam with equal weight
        // on the rpc node side, including gas-charging endpoints
        // such as `iota_executeTransactionBlock`, as this can enable
        // node operators who wish to rate limit their transaction
        // traffic and incentivize high volume clients to choose a
        // suitable rpc provider (or run their own). Later we may want
        // to provide a weight distribution based on the method being called.
        Weight::one(),
        error.map(|e| {
            let error_type = e.to_string();
            let error_weight = normalize(e);
            (error_weight, error_type)
        }),
    );
}

// TODO: refine error matching here
fn normalize(err: ErrorCode) -> Weight {
    match err {
        ErrorCode::ParseError | ErrorCode::InvalidRequest | ErrorCode::InvalidParams => {
            Weight::one()
        }
        ErrorCode::ServerError(i) if i == TRANSACTION_NOT_FOUND_ERROR_CODE => Weight::zero(),
        // e.g. invalid client signature
        ErrorCode::ServerError(i) if i == TRANSACTION_EXECUTION_CLIENT_ERROR_CODE => Weight::one(),
        _ => Weight::zero(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::Arc,
    };

    use axum::{body::Body, extract::ConnectInfo, http::Request, routing::post};
    use hyper::StatusCode;
    use iota_json_rpc_api::{
        TRANSACTION_EXECUTION_CLIENT_ERROR_CODE, TRANSACTION_NOT_FOUND_ERROR_CODE,
    };
    use iota_traffic_controller::{
        TrafficController, log_capture::capture_plain_async, metrics::TrafficControllerMetrics,
    };
    use iota_types::traffic_control::{
        AccessRule, AccessRuleAction, AccessRules, Forwarder, PolicyConfig, PolicyType,
        SimulationGasLimitConfig, Weight,
    };
    use jsonrpsee::{Extensions, core::server::Methods, types::ErrorCode};
    use tower::ServiceExt;

    use super::{
        JsonRpcService, RequestClientIp, TOO_MANY_REQUESTS_MSG, json_rpc_handler, normalize,
        reserve_simulation_gas,
    };
    use crate::routing_layer::RpcRouter;

    const CLIENT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000);

    /// A JSON-RPC router whose traffic controller runs the given spam and error
    /// policies.
    fn router(
        spam_policy_type: PolicyType,
        error_policy_type: PolicyType,
    ) -> (axum::Router, Arc<TrafficController>) {
        router_with_rules(spam_policy_type, error_policy_type, AccessRules::default())
    }

    /// Like [`router`], with the given access rules.
    fn router_with_rules(
        spam_policy_type: PolicyType,
        error_policy_type: PolicyType,
        access_rules: AccessRules,
    ) -> (axum::Router, Arc<TrafficController>) {
        router_with_policy_config_and_methods(
            PolicyConfig {
                spam_policy_type,
                error_policy_type,
                access_rules,
                ..Default::default()
            },
            Methods::new(),
        )
    }

    /// A JSON-RPC router serving `methods`, whose traffic controller runs
    /// `policy_config` without dry run.
    fn router_with_policy_config_and_methods(
        policy_config: PolicyConfig,
        methods: Methods,
    ) -> (axum::Router, Arc<TrafficController>) {
        let (router, traffic_controller, _) = router_with_metrics(false, policy_config, methods);
        (router, traffic_controller)
    }

    /// A JSON-RPC router serving `methods`, whose traffic controller runs
    /// `policy_config` with dry run on or off, and the metrics of that traffic
    /// controller.
    fn router_with_metrics(
        dry_run: bool,
        policy_config: PolicyConfig,
        methods: Methods,
    ) -> (
        axum::Router,
        Arc<TrafficController>,
        Arc<TrafficControllerMetrics>,
    ) {
        let policy_config = PolicyConfig {
            connection_blocklist_ttl_sec: 120,
            spam_sample_rate: Weight::one(),
            dry_run,
            ..policy_config
        };
        let metrics = Arc::new(TrafficControllerMetrics::new_for_tests());
        let traffic_controller = Arc::new(TrafficController::init(policy_config, metrics.clone()));
        traffic_controller.set_max_simulation_computation(100);
        let service = JsonRpcService::new(
            methods,
            RpcRouter::new(HashMap::new(), false),
            (),
            Some(traffic_controller.clone()),
            Extensions::new(),
        );
        let router = axum::Router::new()
            .route("/", post(json_rpc_handler::<()>))
            .with_state(service);
        (router, traffic_controller, metrics)
    }

    async fn send(
        router: &axum::Router,
        content_type: Option<&str>,
        body: impl Into<Body>,
    ) -> (StatusCode, String) {
        let mut request = Request::post("/").extension(ConnectInfo(CLIENT));
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        let response = router
            .clone()
            .oneshot(request.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// A request with a JSON body still reaches the method dispatch and is
    /// tallied.
    #[tokio::test]
    async fn parsed_requests_are_served_and_tallied() {
        let (router, traffic_controller) = router(PolicyType::TestNConnIP(1), PolicyType::NoOp);
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"unknown_method"}"#;

        let (status, body) = send(&router, Some("application/json"), request).await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Method not found"), "{body}");
        assert!(!traffic_controller.check(&Some(CLIENT.ip()), &None).is_ok());
    }

    /// A request from a client that an allow rule serves is not tallied, so no
    /// policy blocks the client.
    #[tokio::test]
    async fn requests_from_an_allowed_client_are_not_tallied() {
        let (router, traffic_controller) = router_with_rules(
            PolicyType::TestNConnIP(1),
            PolicyType::TestNConnIP(1),
            AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Allow,
                    network: CLIENT.ip().to_string(),
                }],
                ..Default::default()
            },
        );
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"unknown_method"}"#;

        for _ in 0..3 {
            let (_, body) = send(&router, Some("application/json"), request).await;
            assert!(body.contains("Method not found"), "{body}");
            send(&router, Some("application/json"), "not-json").await;
        }
        // Without the rule the blocklist applies, so the client is served only
        // if no policy blocked it.
        traffic_controller
            .remove_access_rule(AccessRuleAction::Allow, &CLIENT.ip().to_string())
            .unwrap();
        assert!(traffic_controller.check(&Some(CLIENT.ip()), &None).is_ok());
    }

    /// A module with one method, `test_simulate`, that reserves simulation gas
    /// as the simulation methods do, and answers whether it reserved any.
    fn simulating_methods() -> Methods {
        let mut module = jsonrpsee::RpcModule::new(());
        module
            .register_method("test_simulate", |_, _, extensions| {
                reserve_simulation_gas(extensions)
                    .map(|reservation| reservation.is_some())
                    .map_err(jsonrpsee::core::ClientError::from)
                    .map_err(iota_json_rpc_api::error_object_from_rpc)
            })
            .unwrap();
        module.into()
    }

    /// A module with one method, `test_client`, that answers the
    /// [`RequestClientIp`] of its request.
    fn client_methods() -> Methods {
        let mut module = jsonrpsee::RpcModule::new(());
        module
            .register_method("test_client", |_, _, ext| {
                ext.get::<RequestClientIp>()
                    .map(|client| client.0.to_string())
            })
            .unwrap();
        module.into()
    }

    /// Sends `router` a `test_client` request with one client IP header for
    /// each of `users`, and returns the JSON-RPC response.
    async fn call_test_client(router: &axum::Router, users: &[&str]) -> serde_json::Value {
        let headers = users
            .iter()
            .map(|user| ("x-forwarded-for", *user))
            .collect::<Vec<_>>();
        call_test_client_with_headers(router, &headers).await
    }

    /// Sends `router` a `test_client` request whose `x-forwarded-for` value is
    /// the raw bytes `header`, and returns the JSON-RPC response.
    async fn call_test_client_bytes(router: &axum::Router, header: &[u8]) -> serde_json::Value {
        let request = Request::post("/")
            .extension(ConnectInfo(CLIENT))
            .header("content-type", "application/json")
            .header(
                "x-forwarded-for",
                hyper::header::HeaderValue::from_bytes(header).unwrap(),
            )
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"test_client"}"#,
            ))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Sends `router` a `test_client` request with `headers`, and returns the
    /// JSON-RPC response.
    async fn call_test_client_with_headers(
        router: &axum::Router,
        headers: &[(&str, &str)],
    ) -> serde_json::Value {
        let mut request = Request::post("/")
            .extension(ConnectInfo(CLIENT))
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"test_client"}"#;
        let response = router
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// The `test_client` answer of `router` to a request with one client IP
    /// header for each of `users`.
    async fn request_client(router: &axum::Router, users: &[&str]) -> String {
        let response = call_test_client(router, users).await;
        response["result"]
            .as_str()
            .unwrap_or_else(|| panic!("no result in {response}"))
            .to_string()
    }

    /// A method sees the user that a forwarder names in one client IP header as
    /// the client of the request, and the connection address for any other
    /// request, also when traffic control is off.
    #[tokio::test]
    async fn a_method_sees_the_client_of_its_request() {
        let (router, _) = router_with_policy_config_and_methods(
            PolicyConfig {
                access_rules: AccessRules {
                    forwarders: vec![Forwarder::new(CLIENT.ip().to_string())],
                    ..Default::default()
                },
                ..Default::default()
            },
            client_methods(),
        );
        assert_eq!(
            request_client(&router, &["198.51.100.7"]).await,
            "198.51.100.7"
        );
        assert_eq!(request_client(&router, &[]).await, "127.0.0.1");
        // A repeated header is entries, and the last one names the user.
        assert_eq!(
            request_client(&router, &["198.51.100.7", "198.51.100.8"]).await,
            "198.51.100.8"
        );

        let (router, _) =
            router_with_policy_config_and_methods(PolicyConfig::default(), client_methods());
        assert_eq!(
            request_client(&router, &["198.51.100.7"]).await,
            "127.0.0.1"
        );

        let service = JsonRpcService::new(
            client_methods(),
            RpcRouter::new(HashMap::new(), false),
            (),
            None,
            Extensions::new(),
        );
        let router = axum::Router::new()
            .route("/", post(json_rpc_handler::<()>))
            .with_state(service);
        assert_eq!(
            request_client(&router, &["198.51.100.7"]).await,
            "127.0.0.1"
        );
    }

    /// Asserts that `response` refuses its request as traffic control does:
    /// `ServerIsBusy` with the message "Too many requests".
    fn assert_refused_by_traffic_control(response: &serde_json::Value) {
        assert_eq!(
            response["error"]["code"],
            ErrorCode::ServerIsBusy.code(),
            "{response}"
        );
        assert_eq!(
            response["error"]["message"], TOO_MANY_REQUESTS_MSG,
            "{response}"
        );
    }

    /// A config whose one forwarder is the client of the test requests, with
    /// `deny` as its deny rules.
    fn with_the_test_client_as_forwarder(deny: &[&str]) -> PolicyConfig {
        PolicyConfig {
            access_rules: AccessRules {
                rules: deny
                    .iter()
                    .map(|network| AccessRule {
                        action: AccessRuleAction::Deny,
                        network: network.to_string(),
                    })
                    .collect(),
                forwarders: vec![Forwarder::new(CLIENT.ip().to_string())],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A deny rule of a user that a forwarder names refuses that user, and the
    /// other users of the forwarder are served.
    #[tokio::test]
    async fn a_denied_user_of_a_forwarder_is_refused_and_its_other_users_are_served() {
        let (router, _) = router_with_policy_config_and_methods(
            with_the_test_client_as_forwarder(&["198.51.100.7"]),
            client_methods(),
        );
        assert_refused_by_traffic_control(&call_test_client(&router, &["198.51.100.7"]).await);
        assert_eq!(
            request_client(&router, &["198.51.100.8"]).await,
            "198.51.100.8"
        );
    }

    /// A forwarder request whose client IP header names no usable user has
    /// the forwarder as its client, so the method sees the address of the
    /// connection: a deny rule for the forwarder refuses it, and a deny rule
    /// for the address in the header does not.
    #[tokio::test]
    async fn a_forwarder_request_naming_no_usable_user_is_a_request_of_the_forwarder() {
        let (router, _) = router_with_policy_config_and_methods(
            with_the_test_client_as_forwarder(&["198.51.100.7"]),
            client_methods(),
        );
        assert_eq!(
            request_client(&router, &["not-an-address"]).await,
            "127.0.0.1"
        );
        let (router, _) = router_with_policy_config_and_methods(
            with_the_test_client_as_forwarder(&["127.0.0.1"]),
            client_methods(),
        );
        assert_refused_by_traffic_control(&call_test_client(&router, &["not-an-address"]).await);
    }

    /// The router reads the header of a listed forwarder only: a deny rule for
    /// the address that the header names refuses the request of the
    /// forwarder, and does not refuse a client that is no forwarder. The
    /// forwarder that names no usable user is counted by its reason, and a
    /// client that is no forwarder is not.
    #[tokio::test]
    async fn the_header_decides_for_a_listed_forwarder_and_not_for_another_client() {
        let (router, _, metrics) = router_with_metrics(
            false,
            with_the_test_client_as_forwarder(&["198.51.100.7"]),
            client_methods(),
        );
        assert_refused_by_traffic_control(&call_test_client(&router, &["198.51.100.7"]).await);
        assert_eq!(
            request_client(&router, &["not-an-address"]).await,
            "127.0.0.1"
        );
        assert_eq!(
            metrics
                .forwarder_requests_naming_no_user
                .with_label_values(&["127.0.0.1", "not_an_address"])
                .get(),
            1
        );

        let (router, _, metrics) = router_with_metrics(
            false,
            PolicyConfig {
                access_rules: AccessRules {
                    forwarders: vec![Forwarder::new("10.0.0.5")],
                    ..with_the_test_client_as_forwarder(&["198.51.100.7"]).access_rules
                },
                ..Default::default()
            },
            client_methods(),
        );
        assert_eq!(
            request_client(&router, &["198.51.100.7"]).await,
            "127.0.0.1",
            "the header of a client that is no forwarder is ignored"
        );
        assert_eq!(
            metrics
                .forwarded_requests
                .with_label_values(&["10.0.0.5"])
                .get(),
            0
        );
    }

    /// Under dry run, as the shipped default has it, the node still refuses a
    /// selected entry that is not valid UTF-8, with its text, and serves the
    /// request that a deny rule for the forwarder refuses, after it counts the
    /// refusal as a dry-run refusal.
    #[tokio::test]
    async fn the_refusals_hold_with_dry_run_on_and_the_deny_rule_of_a_forwarder_only_counts() {
        for dry_run in [false, true] {
            let (router, _, metrics) = router_with_metrics(
                dry_run,
                with_the_test_client_as_forwarder(&["127.0.0.1"]),
                client_methods(),
            );
            let refused = call_test_client_bytes(&router, b"198.51.100.7, \x80").await;
            assert_eq!(
                refused["error"]["code"],
                ErrorCode::InvalidRequest.code(),
                "dry run {dry_run}: {refused}"
            );
            assert_eq!(
                refused["error"]["message"],
                "The x-forwarded-for entry this node selects is not valid UTF-8.",
                "dry run {dry_run}: {refused}"
            );
            let denied = call_test_client(&router, &["198.51.100.8"]).await;
            if dry_run {
                assert_eq!(denied["result"], "198.51.100.8", "{denied}");
                assert_eq!(metrics.num_dry_run_deny_rule_requests.get(), 1);
            } else {
                assert_refused_by_traffic_control(&denied);
            }
        }
    }

    /// Three requests that the node refuses for an unreadable entry log one
    /// line, the rate-limited warning of the traffic controller, and no error
    /// line of the router.
    #[tokio::test]
    async fn three_refused_requests_log_one_line() {
        let (router, _) = router_with_policy_config_and_methods(
            with_the_test_client_as_forwarder(&[]),
            client_methods(),
        );
        let (responses, log) = capture_plain_async(async {
            let mut responses = Vec::new();
            for _ in 0..3 {
                responses.push(call_test_client_bytes(&router, b"198.51.100.7, \x80").await);
            }
            responses
        })
        .await;
        for response in responses {
            assert_eq!(
                response["error"]["code"],
                ErrorCode::InvalidRequest.code(),
                "{response}"
            );
        }
        let [line] = log.lines().try_into().unwrap();
        assert!(
            line.ends_with(
                " WARN iota_traffic_controller::client_access: The forwarder 127.0.0.1 sent an \
                 entry in x-forwarded-for that is not valid UTF-8. The node refuses the request"
            ),
            "{line}"
        );
    }

    /// The node refuses a request of a forwarder whose selected entry is not
    /// valid UTF-8, before traffic control, with the code `InvalidRequest` and
    /// the whole text of the cause. Bytes outside the selected entry do not
    /// matter (positive control).
    #[tokio::test]
    async fn a_forwarder_request_with_an_unreadable_entry_is_refused_with_its_text() {
        let (router, _) = router_with_policy_config_and_methods(
            with_the_test_client_as_forwarder(&[]),
            client_methods(),
        );
        let call = |header: &'static [u8]| {
            let router = router.clone();
            async move {
                let request = Request::post("/")
                    .extension(ConnectInfo(CLIENT))
                    .header("content-type", "application/json")
                    .header(
                        "x-forwarded-for",
                        hyper::header::HeaderValue::from_bytes(header).unwrap(),
                    )
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"test_client"}"#,
                    ))
                    .unwrap();
                let response = router.oneshot(request).await.unwrap();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let refused = call(b"198.51.100.7, \x80").await;
        assert_eq!(
            refused["error"]["code"],
            ErrorCode::InvalidRequest.code(),
            "{refused}"
        );
        assert_eq!(
            refused["error"]["message"],
            "The x-forwarded-for entry this node selects is not valid UTF-8.",
            "{refused}"
        );
        let served = call(b"\x80, 198.51.100.7").await;
        assert_eq!(served["result"], "198.51.100.7", "{served}");
    }

    /// A deny rule of a forwarder refuses its requests also when they name a
    /// user.
    #[tokio::test]
    async fn a_denied_forwarder_is_refused_for_the_users_it_names() {
        let (router, _) = router_with_policy_config_and_methods(
            with_the_test_client_as_forwarder(&[&CLIENT.ip().to_string()]),
            client_methods(),
        );
        assert_refused_by_traffic_control(&call_test_client(&router, &["198.51.100.8"]).await);
    }

    /// The spam policy counts a forwarded request for the user that the
    /// forwarder names, not for the forwarder. A user that breaches it is
    /// refused, while the other users of the forwarder and the forwarder
    /// itself are served.
    #[tokio::test]
    async fn the_spam_policy_counts_a_forwarded_request_for_its_user() {
        let (router, _) = router_with_policy_config_and_methods(
            PolicyConfig {
                spam_policy_type: PolicyType::TestNConnIP(1),
                ..with_the_test_client_as_forwarder(&[])
            },
            client_methods(),
        );
        assert_eq!(
            request_client(&router, &["198.51.100.7"]).await,
            "198.51.100.7"
        );
        assert_refused_by_traffic_control(&call_test_client(&router, &["198.51.100.7"]).await);
        assert_eq!(
            request_client(&router, &["198.51.100.8"]).await,
            "198.51.100.8"
        );
        assert_eq!(request_client(&router, &[]).await, CLIENT.ip().to_string());
    }

    /// A gas limit of 100, equal to the computation limit of one transaction
    /// that [`router_with_policy_config_and_methods`] sets, so that one held
    /// reservation takes the whole balance, and an error policy that blocks a
    /// client on its first error.
    fn gas_limited(access_rules: AccessRules) -> PolicyConfig {
        PolicyConfig {
            error_policy_type: PolicyType::TestNConnIP(1),
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            }),
            access_rules,
            ..Default::default()
        }
    }

    /// A method that reserves simulation gas, as the simulation methods do,
    /// is refused with `ServerIsBusy` once its client is over the limit. Its
    /// `data.reason` tells it from the other refusals with that code, and the
    /// time to retry is in the message and in `data.retry_after_secs`. The
    /// refusal does not feed the error policy, so the client is not blocked.
    #[tokio::test]
    async fn a_simulation_over_the_gas_limit_is_refused_as_busy() {
        let (router, traffic_controller) = router_with_policy_config_and_methods(
            gas_limited(AccessRules::default()),
            simulating_methods(),
        );
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"test_simulate"}"#;

        // Hold the whole balance, so that the request finds none left.
        let _held = traffic_controller
            .check(&Some(CLIENT.ip()), &None)
            .unwrap()
            .reserve_simulation_gas()
            .unwrap();
        let (_, body) = send(&router, Some("application/json"), request).await;
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let error = &response["error"];
        assert_eq!(error["code"], ErrorCode::ServerIsBusy.code(), "{body}");
        assert_eq!(
            error["data"]["reason"], "simulation_gas_limit_reached",
            "{body}"
        );
        let retry_secs: u64 = error["message"]
            .as_str()
            .and_then(|message| message.strip_prefix("too many simulations, retry in "))
            .and_then(|rest| {
                rest.strip_suffix("s, or earlier if your other simulations are still running")
            })
            .and_then(|secs| secs.parse().ok())
            .unwrap_or_else(|| panic!("no retry time in the message: {body}"));
        // The client can read the same retry time without parsing the message.
        assert_eq!(error["data"]["retry_after_secs"], retry_secs, "{body}");
        assert!(traffic_controller.check(&Some(CLIENT.ip()), &None).is_ok());
    }

    /// The decision of the traffic controller reaches the simulation methods,
    /// so a client that an allow rule serves has no gas limit, while the same
    /// client without the rule reserves gas.
    #[tokio::test]
    async fn an_allowed_client_reserves_no_simulation_gas() {
        let (router, traffic_controller) = router_with_policy_config_and_methods(
            gas_limited(AccessRules::default()),
            simulating_methods(),
        );
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"test_simulate"}"#;
        let (_, body) = send(&router, Some("application/json"), request).await;
        assert!(
            body.contains(r#""result":true"#),
            "without an allow rule the request reserves gas: {body}"
        );

        // Hold the whole balance of the client's address while no rule allows
        // it, then allow it.
        let _held = traffic_controller
            .check(&Some(CLIENT.ip()), &None)
            .unwrap()
            .reserve_simulation_gas()
            .unwrap();
        traffic_controller
            .add_access_rule(AccessRuleAction::Allow, &CLIENT.ip().to_string())
            .unwrap();
        let (_, body) = send(&router, Some("application/json"), request).await;
        assert!(
            body.contains(r#""result":false"#),
            "with an allow rule the request reserves no gas and is not refused: {body}"
        );
    }

    /// A request of a forwarder with no header is a request of the forwarder,
    /// so it reserves the simulation gas of the forwarder: it is refused once
    /// the balance of the forwarder is used up.
    #[tokio::test]
    async fn a_forwarder_request_with_no_header_reserves_the_simulation_gas_of_the_forwarder() {
        let (router, traffic_controller) = router_with_policy_config_and_methods(
            gas_limited(AccessRules {
                forwarders: vec![Forwarder::new(CLIENT.ip().to_string())],
                ..Default::default()
            }),
            simulating_methods(),
        );
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"test_simulate"}"#;
        let (_, body) = send(&router, Some("application/json"), request).await;
        assert!(body.contains(r#""result":true"#), "{body}");
        // The balance of the forwarder, which is the client, is used up
        // meanwhile.
        let _held = traffic_controller
            .check(&Some(CLIENT.ip()), &None)
            .unwrap()
            .reserve_simulation_gas()
            .unwrap()
            .expect("the limit is on");
        for _ in 0..2 {
            let (_, body) = send(&router, Some("application/json"), request).await;
            let response: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                response["error"]["data"]["reason"], "simulation_gas_limit_reached",
                "{body}"
            );
        }
    }

    /// A body the `Json` extractor rejects keeps its status and is tallied, and
    /// the same request is refused once the client is blocked.
    #[tokio::test]
    async fn rejected_bodies_are_tallied_and_checked() {
        let json = Some("application/json");
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"rpc.discover"}"#;
        let too_large = vec![b' '; 3 * 1024 * 1024];
        for (content_type, body, status) in [
            (json, b"not-json".to_vec(), StatusCode::BAD_REQUEST),
            (
                None,
                request.as_bytes().to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (json, too_large, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let (router, traffic_controller) = router(PolicyType::TestNConnIP(1), PolicyType::NoOp);

            assert_eq!(send(&router, content_type, body.clone()).await.0, status);
            assert!(
                !traffic_controller.check(&Some(CLIENT.ip()), &None).is_ok(),
                "{status}: the rejected request must be tallied"
            );

            let (blocked_status, blocked_body) = send(&router, content_type, body).await;
            assert_eq!(blocked_status, StatusCode::OK, "{status}");
            assert!(
                blocked_body.contains(TOO_MANY_REQUESTS_MSG),
                "{blocked_body}"
            );
        }
    }

    /// A body the `Json` extractor rejects is tallied as a client error.
    #[tokio::test]
    async fn rejected_bodies_feed_the_error_policy() {
        let (router, traffic_controller) = router(PolicyType::NoOp, PolicyType::TestNConnIP(1));

        let (status, _) = send(&router, Some("application/json"), "not-json").await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!traffic_controller.check(&Some(CLIENT.ip()), &None).is_ok());
    }

    #[test]
    fn transaction_not_found_has_zero_error_weight() {
        assert_eq!(
            normalize(ErrorCode::ServerError(TRANSACTION_NOT_FOUND_ERROR_CODE)),
            Weight::zero()
        );
    }

    #[test]
    fn client_errors_have_full_error_weight() {
        assert_eq!(normalize(ErrorCode::ParseError), Weight::one());
        assert_eq!(normalize(ErrorCode::InvalidParams), Weight::one());
        assert_eq!(
            normalize(ErrorCode::ServerError(
                TRANSACTION_EXECUTION_CLIENT_ERROR_CODE
            )),
            Weight::one()
        );
    }
}

async fn process_request<L: Logger>(
    req: Request<'_>,
    api_version: Option<&str>,
    call: CallData<'_, L>,
) -> MethodResponse {
    let CallData {
        methods,
        rpc_router,
        logger,
        extensions,
        max_response_body_size,
        request_start,
    } = call;
    let conn_id = ConnectionId(0); // unused

    let name = rpc_router.route(&req.method, api_version);
    let params = Params::new(req.params.as_ref().map(|params| params.get()));

    let id = req.id;

    let response = match methods.method_with_name(name) {
        None => {
            logger.on_call(name, params.clone(), MethodKind::NotFound);
            MethodResponse::error(id, ErrorObject::from(ErrorCode::MethodNotFound))
        }
        Some((name, method)) => match method {
            MethodCallback::Sync(callback) => {
                logger.on_call(name, params.clone(), MethodKind::MethodCall);
                (callback)(id, params, max_response_body_size as usize, extensions)
            }
            MethodCallback::Async(callback) => {
                logger.on_call(name, params.clone(), MethodKind::MethodCall);

                let id = id.into_owned();
                let params = params.into_owned();

                (callback)(
                    id,
                    params,
                    conn_id,
                    max_response_body_size as usize,
                    extensions,
                )
                .await
            }
            MethodCallback::Subscription(_) | MethodCallback::Unsubscription(_) => {
                logger.on_call(name, params.clone(), MethodKind::NotFound);
                // Subscriptions not supported on HTTP
                MethodResponse::error(id, ErrorObject::from(ErrorCode::InternalError))
            }
        },
    };

    logger.on_result(
        name,
        response.is_success(),
        response.as_error_code(),
        request_start,
    );
    response
}

/// Figure out if this is a sufficiently complete request that we can extract an
/// [`Id`] out of, or just plain unparsable garbage.
pub fn prepare_error(data: &str) -> (Id<'_>, ErrorCode) {
    match serde_json::from_str::<InvalidRequest>(data) {
        Ok(InvalidRequest { id }) => (id, ErrorCode::InvalidRequest),
        Err(_) => (Id::Null, ErrorCode::ParseError),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CallData<'a, L: Logger> {
    logger: &'a L,
    methods: &'a Methods,
    rpc_router: &'a RpcRouter,
    extensions: Extensions,
    max_response_body_size: u32,
    request_start: L::Instant,
}
