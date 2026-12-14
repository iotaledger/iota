// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Tower [`Layer`] that wires the shared [`TrafficController`] into the
//! gRPC server.
//!
//! The layer extracts the client IP and tallies each request against the
//! traffic controller, deriving the error weight from the response's gRPC
//! status code. A request that nothing tallied, such as one the client resets
//! while its handler awaits, is tallied as one request without an error once
//! it ends. A batch API's items are invisible at this level: their results
//! ride in the response body — embedded in a unary response or produced lazily
//! by a stream — while the layer only inspects the response status, so a batch
//! would count as a single request regardless of how many items it carries.
//! Handlers report each item through the [`TallyHandle`] request extension: an
//! item of a batch counts as one request for the spam policy, and a per-item
//! client error additionally feeds the error policy. A read of items reports
//! its response items and rendered fields too. `GetObjects` and
//! `GetTransactions` count one request for each item, and a list read counts
//! one request for the call. A handler tallies its items in one of
//! two ways. It tallies them before it returns, which also makes the layer
//! skip its default per-request tally. Or it tallies them after it returns, as
//! its response stream is consumed: it then calls
//! [`TallyHandle::mark_accounted`] up front, so the layer still skips that
//! tally.
//!
//! [check]: iota_traffic_controller::TrafficController::check
//! [tally]: iota_traffic_controller::CheckedClient::tally

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use iota_traffic_controller::{
    CheckedClient, SimulationGasRefusal, SimulationGasReservation, TrafficController,
};
use iota_types::traffic_control::Weight;
use tonic::{Code, Status, transport::server::TcpConnectInfo};
use tower::{Layer, Service};
use tracing::warn;

/// Tower [`Layer`] that integrates the shared traffic controller.
#[derive(Clone)]
pub struct TrafficControlLayer {
    traffic_controller: Arc<TrafficController>,
}

impl TrafficControlLayer {
    pub fn new(traffic_controller: Arc<TrafficController>) -> Self {
        Self { traffic_controller }
    }
}

impl<S> Layer<S> for TrafficControlLayer {
    type Service = TrafficControlService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TrafficControlService {
            inner,
            traffic_controller: self.traffic_controller.clone(),
        }
    }
}

/// Tower [`Service`] wrapper that gates requests through the traffic
/// controller.
#[derive(Clone)]
pub struct TrafficControlService<S> {
    inner: S,
    traffic_controller: Arc<TrafficController>,
}

impl<S, ReqBody, ResBody> Service<http::Request<ReqBody>> for TrafficControlService<S>
where
    S: Service<http::Request<ReqBody>, Response = http::Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    ReqBody: Send + 'static,
    ResBody: Default + Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<ReqBody>) -> Self::Future {
        let traffic_controller = self.traffic_controller.clone();
        let remote_addr = req
            .extensions()
            .get::<TcpConnectInfo>()
            .and_then(|info| info.remote_addr());
        let resolution =
            traffic_controller.resolve_client(remote_addr.map(|addr| addr.ip()), req.headers());
        if resolution.status().should_refuse_request() {
            if !resolution.status().is_logged_at_a_limited_rate() {
                warn!("Request from {remote_addr:?}: {}", resolution.status());
            }
            let response = Status::invalid_argument(resolution.status().to_string()).into_http();
            return Box::pin(async move { Ok(response) });
        }
        let checked_client = traffic_controller.check_resolved_client(&resolution);

        // Tower contract: `self.inner` is the ready one (poll_ready set it up),
        // so call it and leave the clone for the next request.
        let cloned = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, cloned);

        Box::pin(async move {
            let Ok(checked_client) = checked_client else {
                return Ok(Status::resource_exhausted("Too many requests").into_http());
            };

            // Created after the check, so a refused request is not charged.
            let tally_handle = TallyHandle::new(checked_client);
            let mut req = req;
            req.extensions_mut().insert(tally_handle.clone());

            let response = inner.call(req).await?;
            // Batch handlers account for each embedded item themselves; only
            // tally the request here when a handler didn't.
            if !tally_handle.per_item_accounted() {
                let code =
                    Status::from_header_map(response.headers()).map_or(Code::Ok, |s| s.code());
                tally_handle.tally(code, 0, 0);
            }
            Ok(response)
        })
    }
}

/// Request extension through which a batch handler reports each per-item result
/// to the traffic controller.
///
/// A batch API's items are invisible to the transport-level layer: their
/// per-item errors are embedded in an otherwise successful response, and a
/// batch would otherwise count as a single request no matter how many items it
/// carries. Reporting each item of a batch makes it count as one request for
/// the spam policy and, on a client error, feeds the error policy — so
/// batching cannot dilute a client's request rate or hide its errors. A list
/// read is not a batch: it counts one request for the call, and its items count
/// as response items.
///
/// If nothing tallied the request, it is charged as one request when the last
/// copy of the handle is dropped. A copy kept past the request delays that
/// charge. Nothing is charged for a client that an allow rule serves, or for a
/// request that dry run serves and the node would refuse.
#[derive(Clone)]
pub struct TallyHandle(Arc<TallyState>);

struct TallyState {
    checked_client: CheckedClient,
    per_item_accounted: AtomicBool,
    tallied: AtomicBool,
}

impl Drop for TallyState {
    fn drop(&mut self) {
        if !*self.tallied.get_mut() {
            tally(&self.checked_client, Code::Ok, 0, 0);
        }
    }
}

impl TallyHandle {
    pub(crate) fn new(checked_client: CheckedClient) -> Self {
        Self(Arc::new(TallyState {
            checked_client,
            per_item_accounted: AtomicBool::new(false),
            tallied: AtomicBool::new(false),
        }))
    }

    /// Whether a handler has accounted for this request's items itself, in
    /// which case the layer skips its default one-tally-per-request
    /// accounting.
    fn per_item_accounted(&self) -> bool {
        self.0.per_item_accounted.load(Ordering::Relaxed)
    }

    /// Signal that the handler will account for this request's items itself, so
    /// the layer skips its default one-tally-per-request accounting. Call this
    /// when the per-item tallies happen later than the handler returns — e.g. a
    /// streaming handler that tallies each item as its response stream is
    /// consumed, after the layer has already checked the flag.
    pub fn mark_accounted(&self) {
        self.0.per_item_accounted.store(true, Ordering::Relaxed);
    }

    /// Account for one item of a batch response: count it as one request for
    /// the spam policy and, if `code` is a client error, feed the error policy.
    /// Passing `Code::Ok` contributes to the spam policy only.
    ///
    /// Also signals the layer to skip its default per-request tally, so a batch
    /// is charged per item rather than once.
    pub fn tally_item(&self, code: Code) {
        self.mark_accounted();
        self.tally(code, 0, 0);
    }

    /// Account for each item of a batch response by its status code (see
    /// [`Self::tally_item`]).
    pub fn tally_items(&self, codes: impl IntoIterator<Item = Code>) {
        for code in codes {
            self.tally_item(code);
        }
    }

    /// Account for `count` successful response items of a read: each counts as
    /// one request for the spam policy and one response item for the
    /// response-item dimension, and contributes `rendered_fields_per_item`
    /// server-rendered fields (as its read mask selects) to the rendered-field
    /// dimension. Also marks the request accounted, so the layer skips its
    /// default per-request tally.
    pub fn tally_response_items(&self, count: usize, rendered_fields_per_item: u32) {
        self.mark_accounted();
        for _ in 0..count {
            self.tally(Code::Ok, 1, rendered_fields_per_item);
        }
    }

    /// Account for the items of a list read that the call tallied as one
    /// request: each of the `count` items counts as one response item, and
    /// contributes `rendered_fields_per_item` rendered fields. No item counts
    /// as a request for the spam policy. Call [`Self::tally_item`] for the
    /// request itself. The tally of each item is its own, so
    /// `spam-sample-rate` samples each item.
    pub fn tally_response_items_of_one_request(&self, count: usize, rendered_fields_per_item: u32) {
        for _ in 0..count {
            self.0
                .checked_client
                .tally_response_counts_only(1, rendered_fields_per_item);
        }
    }

    /// Start to account for one item of a batch response. The returned guard
    /// tallies the item once, as [`Self::tally_item`] does: with the code
    /// passed to [`ItemTallyGuard::tally`], or with `Code::Ok` when it is
    /// dropped before, as when the request ends while the item runs.
    pub(crate) fn start_item_tally(&self) -> ItemTallyGuard<'_> {
        ItemTallyGuard(Some(self))
    }

    /// Reserves gas for one simulation of this request's client, as
    /// [`CheckedClient::reserve_simulation_gas`] does.
    ///
    /// # Errors
    ///
    /// [`SimulationGasRefusal`] while the client's balance is too low.
    pub fn reserve_simulation_gas(
        &self,
    ) -> Result<Option<SimulationGasReservation>, SimulationGasRefusal> {
        self.0.checked_client.reserve_simulation_gas()
    }

    fn tally(&self, code: Code, response_items: u32, rendered_fields: u32) {
        self.0.tallied.store(true, Ordering::Relaxed);
        tally(
            &self.0.checked_client,
            code,
            response_items,
            rendered_fields,
        );
    }
}

/// Tallies one item of a batch response once, see
/// [`TallyHandle::start_item_tally`].
#[must_use = "dropping the guard tallies the item at once"]
pub(crate) struct ItemTallyGuard<'a>(Option<&'a TallyHandle>);

impl ItemTallyGuard<'_> {
    /// Tally the item with `code`.
    pub(crate) fn tally(mut self, code: Code) {
        if let Some(tally_handle) = self.0.take() {
            tally_handle.tally_item(code);
        }
    }
}

impl Drop for ItemTallyGuard<'_> {
    fn drop(&mut self) {
        if let Some(tally_handle) = self.0.take() {
            tally_handle.tally_item(Code::Ok);
        }
    }
}

/// Tallies one request of `checked_client` that ended with `code`.
fn tally(checked_client: &CheckedClient, code: Code, response_items: u32, rendered_fields: u32) {
    let error_info = if matches!(code, Code::Ok) {
        None
    } else {
        Some((normalize(code), format!("{code:?}")))
    };
    checked_client.tally_with_response_counts(
        Weight::one(),
        error_info,
        response_items,
        rendered_fields,
    );
}

/// Map a gRPC status code to a tally weight.
///
/// Mirrors the conservative shape of the JSON-RPC `normalize`: only obvious
/// client-side mistakes contribute to the error-policy budget. Server-side
/// failures (`Internal`, `Unavailable`, `DataLoss`) must not count, or a
/// flaky backend would auto-block legitimate clients.
fn normalize(code: Code) -> Weight {
    match code {
        Code::InvalidArgument
        | Code::FailedPrecondition
        | Code::OutOfRange
        | Code::Unauthenticated
        | Code::PermissionDenied => Weight::one(),
        _ => Weight::zero(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use futures::FutureExt;
    use iota_traffic_controller::log_capture::capture_plain_async;
    use iota_types::traffic_control::{
        AccessRule, AccessRuleAction, AccessRules, Forwarder, PolicyConfig, PolicyType,
    };
    use tower::ServiceExt;

    use super::*;

    const CLIENT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000);

    /// What the handler behind the layer does in [`charges`].
    #[derive(Clone, Copy)]
    enum Handler {
        Answers,
        NeverAnswers,
        Fails,
    }

    /// How many requests one request through the layer is charged for when it
    /// is polled once and then dropped, under `access_rules`. Counts up to 5.
    async fn charges(handler: Handler, access_rules: AccessRules) -> u64 {
        let mut charges = 0;
        for threshold in 1..=5 {
            // Blocks a client on its `threshold`-th request.
            let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
                connection_blocklist_ttl_sec: 120,
                spam_policy_type: PolicyType::TestNConnIP(threshold),
                error_policy_type: PolicyType::NoOp,
                spam_sample_rate: Weight::one(),
                dry_run: false,
                access_rules: access_rules.clone(),
                ..Default::default()
            }));
            let service = TrafficControlLayer::new(traffic_controller.clone()).layer(
                tower::service_fn(move |_: http::Request<()>| async move {
                    match handler {
                        Handler::Answers => Ok(http::Response::new(())),
                        Handler::NeverAnswers => std::future::pending().await,
                        Handler::Fails => Err("failed"),
                    }
                }),
            );
            let mut request = http::Request::new(());
            request.extensions_mut().insert(TcpConnectInfo {
                local_addr: None,
                remote_addr: Some(CLIENT),
            });
            drop(service.oneshot(request).now_or_never());
            // An allow rule serves a blocked client too, so drop the rules to
            // see whether the client was blocked.
            for rule in &access_rules.rules {
                traffic_controller
                    .remove_access_rule(rule.action, &rule.network)
                    .unwrap();
            }
            // Charged at least `threshold` times.
            if traffic_controller.check(&Some(CLIENT.ip()), &None).is_err() {
                charges = threshold;
            }
        }
        charges
    }

    /// A request is charged once, whether it is answered, dropped while its
    /// handler awaits, or failed by the inner service.
    #[tokio::test]
    async fn a_request_is_charged_once() {
        for handler in [Handler::Answers, Handler::NeverAnswers, Handler::Fails] {
            assert_eq!(charges(handler, AccessRules::default()).await, 1);
        }
    }

    /// A request from a client that an allow rule serves is charged to no
    /// policy, so the client is never blocked.
    #[tokio::test]
    async fn a_request_from_an_allowed_client_is_not_charged() {
        let access_rules = AccessRules {
            rules: vec![AccessRule {
                action: AccessRuleAction::Allow,
                network: CLIENT.ip().to_string(),
            }],
            ..Default::default()
        };
        for handler in [Handler::Answers, Handler::NeverAnswers, Handler::Fails] {
            assert_eq!(charges(handler, access_rules.clone()).await, 0);
        }
    }

    /// The status of the answer that the layer gives a request from
    /// [`CLIENT`] with `headers`, under `access_rules`, or `None` when the
    /// request reaches the handler.
    async fn refusal_status(access_rules: AccessRules, headers: http::HeaderMap) -> Option<Status> {
        refusal_status_from(access_rules, headers, Some(CLIENT)).await
    }

    /// As [`refusal_status`], for a request from `remote_addr`.
    async fn refusal_status_from(
        access_rules: AccessRules,
        headers: http::HeaderMap,
        remote_addr: Option<SocketAddr>,
    ) -> Option<Status> {
        refusal_status_under(false, access_rules, headers, remote_addr).await
    }

    /// As [`refusal_status_from`], with dry run on or off.
    async fn refusal_status_under(
        dry_run: bool,
        access_rules: AccessRules,
        headers: http::HeaderMap,
        remote_addr: Option<SocketAddr>,
    ) -> Option<Status> {
        let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
            access_rules,
            dry_run,
            ..Default::default()
        }));
        refusal_status_of(&traffic_controller, headers, remote_addr).await
    }

    /// As [`refusal_status_from`], through `traffic_controller`.
    async fn refusal_status_of(
        traffic_controller: &Arc<TrafficController>,
        headers: http::HeaderMap,
        remote_addr: Option<SocketAddr>,
    ) -> Option<Status> {
        let service = TrafficControlLayer::new(traffic_controller.clone()).layer(
            tower::service_fn(|_: http::Request<()>| async {
                Ok::<_, std::convert::Infallible>(http::Response::new(()))
            }),
        );
        let mut request = http::Request::new(());
        *request.headers_mut() = headers;
        request.extensions_mut().insert(TcpConnectInfo {
            local_addr: None,
            remote_addr,
        });
        let response = service.oneshot(request).await.unwrap();
        Status::from_header_map(response.headers())
    }

    /// The headers of a request that names `user` in `x-forwarded-for`.
    fn naming(user: &'static str) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        headers.insert("x-forwarded-for", http::HeaderValue::from_static(user));
        headers
    }

    /// An access rules value with the deny rule `network` and `forwarders`.
    fn denying(network: &str, forwarders: Vec<Forwarder>) -> AccessRules {
        AccessRules {
            rules: vec![AccessRule {
                action: AccessRuleAction::Deny,
                network: network.to_string(),
            }],
            forwarders,
            ..Default::default()
        }
    }

    /// A forwarder request whose client IP header names no usable user is a
    /// request of the forwarder: it reaches the handler, and a deny rule for
    /// the forwarder refuses it with the text of every refusal.
    #[tokio::test]
    async fn a_forwarder_request_naming_no_usable_user_is_a_request_of_the_forwarder() {
        let mut header_naming_no_user = http::HeaderMap::new();
        header_naming_no_user.insert(
            "x-forwarded-for",
            http::HeaderValue::from_static("not-an-address"),
        );
        let forwarder = AccessRules {
            forwarders: vec![Forwarder::new(CLIENT.ip().to_string())],
            ..Default::default()
        };
        assert!(
            refusal_status(forwarder.clone(), header_naming_no_user.clone())
                .await
                .is_none(),
            "the request reaches the handler"
        );
        let status = refusal_status(
            AccessRules {
                rules: vec![AccessRule {
                    action: AccessRuleAction::Deny,
                    network: CLIENT.ip().to_string(),
                }],
                ..forwarder
            },
            header_naming_no_user,
        )
        .await
        .expect("the layer refuses the request");
        assert_eq!(
            (status.code(), status.message()),
            (Code::ResourceExhausted, "Too many requests")
        );

        // The layer reads the header of a listed forwarder only: a deny rule
        // for the user that the header names refuses the request of the
        // forwarder, and does not refuse a client that is no forwarder.
        let deny_the_user = |forwarders| denying("198.51.100.7", forwarders);
        let status = refusal_status(
            deny_the_user(vec![Forwarder::new(CLIENT.ip().to_string())]),
            naming("198.51.100.7"),
        )
        .await
        .expect("the layer refuses the user that the forwarder names");
        assert_eq!(
            (status.code(), status.message()),
            (Code::ResourceExhausted, "Too many requests")
        );
        assert!(
            refusal_status(deny_the_user(vec![]), naming("198.51.100.7"))
                .await
                .is_none(),
            "a client that is no forwarder is served, whatever it names"
        );
    }

    /// The node refuses a request before traffic control, with the whole text
    /// of the cause: a forwarder whose selected entry is not valid UTF-8, and
    /// a request with no peer address. Under dry run too.
    #[tokio::test]
    async fn the_node_refuses_an_unreadable_entry_and_a_missing_peer_with_their_text() {
        let forwarder = AccessRules {
            forwarders: vec![Forwarder::new(CLIENT.ip().to_string())],
            ..Default::default()
        };
        let mut unreadable = http::HeaderMap::new();
        unreadable.insert(
            "x-forwarded-for",
            http::HeaderValue::from_bytes(b"198.51.100.7, \x80").unwrap(),
        );
        let status = refusal_status(forwarder.clone(), unreadable.clone())
            .await
            .expect("the layer refuses the request");
        assert_eq!(
            (status.code(), status.message()),
            (
                Code::InvalidArgument,
                "The x-forwarded-for entry this node selects is not valid UTF-8."
            )
        );
        // Positive control: bytes outside the selected entry do not matter.
        let mut readable = http::HeaderMap::new();
        readable.insert(
            "x-forwarded-for",
            http::HeaderValue::from_bytes(b"\x80, 198.51.100.7").unwrap(),
        );
        assert!(refusal_status(forwarder, readable).await.is_none());

        let status = refusal_status_from(AccessRules::default(), http::HeaderMap::new(), None)
            .await
            .expect("the layer refuses the request");
        assert_eq!(
            (status.code(), status.message()),
            (
                Code::InvalidArgument,
                "The request carries no peer address. Check the transport."
            )
        );
    }

    /// Under dry run the node still refuses a selected entry that is not valid
    /// UTF-8 and a request with no peer address, and serves a request that a
    /// deny rule for the forwarder refuses, as the shipped default (dry run on)
    /// has it.
    #[tokio::test]
    async fn the_refusals_hold_with_dry_run_on_and_the_deny_rule_of_a_forwarder_only_counts() {
        let forwarder = Forwarder::new(CLIENT.ip().to_string());
        for dry_run in [false, true] {
            let mut unreadable = http::HeaderMap::new();
            unreadable.insert(
                "x-forwarded-for",
                http::HeaderValue::from_bytes(b"198.51.100.7, \x80").unwrap(),
            );
            let access_rules = AccessRules {
                forwarders: vec![forwarder.clone()],
                ..Default::default()
            };
            let status = refusal_status_under(dry_run, access_rules, unreadable, Some(CLIENT))
                .await
                .unwrap_or_else(|| panic!("dry run {dry_run}: the node serves the entry"));
            assert_eq!(status.code(), Code::InvalidArgument, "dry run {dry_run}");
            let status = refusal_status_under(
                dry_run,
                AccessRules::default(),
                http::HeaderMap::new(),
                None,
            )
            .await
            .unwrap_or_else(|| panic!("dry run {dry_run}: the node serves the missing peer"));
            assert_eq!(status.code(), Code::InvalidArgument, "dry run {dry_run}");

            let denied = refusal_status_under(
                dry_run,
                denying(&CLIENT.ip().to_string(), vec![forwarder.clone()]),
                naming("198.51.100.7"),
                Some(CLIENT),
            )
            .await;
            match (dry_run, denied) {
                (false, Some(status)) => assert_eq!(status.code(), Code::ResourceExhausted),
                (true, None) => {}
                (dry_run, denied) => panic!("dry run {dry_run}: {denied:?}"),
            }
        }
    }

    /// A refused unreadable entry logs the rate-limited warning of the traffic
    /// controller once for three requests, and no second line from the layer.
    /// A request with no peer address has no such warning, so each one logs its
    /// line.
    #[tokio::test]
    async fn three_refused_requests_log_one_line_for_an_unreadable_entry_and_three_for_a_missing_peer()
     {
        let traffic_controller = Arc::new(TrafficController::init_for_test(PolicyConfig {
            access_rules: AccessRules {
                forwarders: vec![Forwarder::new(CLIENT.ip().to_string())],
                ..Default::default()
            },
            dry_run: false,
            ..Default::default()
        }));
        let (statuses, log) = capture_plain_async(async {
            let mut statuses = Vec::new();
            for _ in 0..3 {
                let mut unreadable = http::HeaderMap::new();
                unreadable.insert(
                    "x-forwarded-for",
                    http::HeaderValue::from_bytes(b"198.51.100.7, \x80").unwrap(),
                );
                statuses
                    .push(refusal_status_of(&traffic_controller, unreadable, Some(CLIENT)).await);
            }
            statuses
        })
        .await;
        assert!(statuses.iter().all(|status| {
            status
                .as_ref()
                .is_some_and(|status| status.code() == Code::InvalidArgument)
        }));
        let [line] = log.lines().try_into().unwrap();
        assert!(
            line.ends_with(
                " WARN iota_traffic_controller::client_access: The forwarder 127.0.0.1 sent an \
                 entry in x-forwarded-for that is not valid UTF-8. The node refuses the request"
            ),
            "{line}"
        );

        let (_, log) = capture_plain_async(async {
            for _ in 0..3 {
                refusal_status_of(&traffic_controller, http::HeaderMap::new(), None).await;
            }
        })
        .await;
        let lines = log.lines();
        assert_eq!(lines.len(), 3, "{lines:#?}");
        for line in lines {
            assert!(
                line.ends_with(
                    " WARN iota_grpc_server::traffic_control: Request from None: The request \
                     carries no peer address. Check the transport."
                ),
                "{line}"
            );
        }
    }
}
