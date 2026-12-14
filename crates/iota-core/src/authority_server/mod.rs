// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0
mod validator;
mod validator_peer;
mod validator_v2;

pub mod metrics;
pub mod soft_lock;
#[cfg(test)]
mod test_server;

use std::{net::SocketAddr, sync::Arc};

use iota_network::tonic;
use iota_traffic_controller::{
    CheckedClient, ClientIpStatus, TrafficController, forwarded_hop_depth,
};
use iota_types::{error::*, traffic_control::Weight};
pub use metrics::ValidatorServiceMetrics;
#[cfg(test)]
pub use test_server::{AuthorityServer, AuthorityServerHandle};
use tokio_stream::StreamExt;
use tracing::error;

use crate::{
    authority::AuthorityState, authority_server::soft_lock::PreConsensusSoftLocks,
    consensus_adapter::ConsensusAdapter,
};

type WrappedServiceResponse<T> = Result<(tonic::Response<T>, Weight), tonic::Status>;

type StreamResponse<T> =
    std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<T, tonic::Status>> + Send>>;

/// The validator service.
#[derive(Clone)]
pub struct ValidatorService {
    state: Arc<AuthorityState>,
    consensus_adapter: Arc<ConsensusAdapter>,
    metrics: Arc<ValidatorServiceMetrics>,
    traffic_controller: Option<Arc<TrafficController>>,
    soft_locks: Arc<PreConsensusSoftLocks>,
}

impl ValidatorService {
    /// Creates a new `ValidatorService`.
    pub fn new(
        state: Arc<AuthorityState>,
        consensus_adapter: Arc<ConsensusAdapter>,
        validator_metrics: Arc<ValidatorServiceMetrics>,
        soft_locks: Arc<PreConsensusSoftLocks>,
    ) -> Self {
        let traffic_controller = state.traffic_controller.clone();
        Self {
            state,
            consensus_adapter,
            metrics: validator_metrics,
            traffic_controller,
            soft_locks,
        }
    }

    pub fn new_for_tests(
        state: Arc<AuthorityState>,
        consensus_adapter: Arc<ConsensusAdapter>,
        metrics: Arc<ValidatorServiceMetrics>,
    ) -> Self {
        Self {
            state,
            consensus_adapter,
            metrics,
            traffic_controller: None,
            soft_locks: Arc::new(PreConsensusSoftLocks::new()),
        }
    }

    /// Returns the validator state.
    pub fn validator_state(&self) -> &Arc<AuthorityState> {
        &self.state
    }

    /// Refuses the request when the node does or the traffic controller does.
    /// Otherwise returns the client to tally the request through, or `None`
    /// when traffic control is off. A request that
    /// [`ClientIpStatus::should_refuse_request`] refuses gets
    /// `INVALID_ARGUMENT`.
    fn check_traffic<T>(
        &self,
        request: &tonic::Request<T>,
    ) -> Result<Option<CheckedClient>, tonic::Status> {
        let Some(traffic_controller) = &self.traffic_controller else {
            return Ok(None);
        };
        // Observability gauge: track the hop depth of every request, to detect
        // misconfigured proxies.
        if let Some(num_hops) = forwarded_hop_depth(request.metadata().as_ref()) {
            self.metrics.x_forwarded_for_num_hops.set(num_hops as f64);
        }
        let resolution = traffic_controller.resolve_client(
            request.remote_addr().map(|addr| addr.ip()),
            request.metadata().as_ref(),
        );
        let status = resolution.status();
        if matches!(status, ClientIpStatus::SocketAddrMissing) {
            self.metrics.connection_ip_not_found.inc();
        }
        if status.should_refuse_request() {
            if !status.is_logged_at_a_limited_rate() {
                error!("{status}");
            }
            return Err(tonic::Status::invalid_argument(status.to_string()));
        }
        let checked_client = traffic_controller
            .check_resolved_client(&resolution)
            .map_err(|_| tonic::Status::from_error(IotaError::TooManyRequests.into()))?;
        Ok(Some(checked_client))
    }

    fn tally_traffic<T>(
        &self,
        checked_client: Option<CheckedClient>,
        response: Result<(T, Weight), tonic::Status>,
    ) -> Result<T, tonic::Status> {
        let (spam_weight, error, unwrapped): (Weight, Option<IotaError>, Result<T, tonic::Status>) =
            match response {
                Ok((result, w)) => (w, None, Ok(result)),
                Err(status) => (
                    Weight::zero(),
                    Some(IotaError::from(status.clone())),
                    Err(status),
                ),
            };
        record_tally(checked_client.as_ref(), spam_weight, error);
        unwrapped
    }

    /// Checks traffic control, then extracts the domain request from a proto
    /// request. Shared pre-processing for both unary and streaming handlers.
    /// Returns the domain request and its client, as [`Self::check_traffic`]
    /// gives it.
    async fn pre_handle<ProtoReq, DomainReq>(
        &self,
        request: tonic::Request<ProtoReq>,
    ) -> Result<(DomainReq, Option<CheckedClient>), tonic::Status>
    where
        ProtoReq: TryInto<DomainReq>,
        ProtoReq::Error: std::fmt::Display,
    {
        let checked_client = self.check_traffic(&request)?;
        // TODO(#11095): move deserialization off the critical path (spawn_blocking).
        let domain_req = request.into_inner().try_into().map_err(|e| {
            // A request that does not convert still costs the node work, so it
            // charges the spam policy like any other request.
            record_tally(checked_client.as_ref(), Weight::one(), None);
            tonic::Status::internal(format!("request conversion failed: {e}"))
        })?;
        Ok((domain_req, checked_client))
    }

    /// Tallies traffic and converts a single domain response into a proto
    /// tonic response.
    fn post_handle_unary<DomainResp, ProtoResp>(
        &self,
        checked_client: Option<CheckedClient>,
        result: Result<(DomainResp, Weight), tonic::Status>,
    ) -> Result<tonic::Response<ProtoResp>, tonic::Status>
    where
        DomainResp: TryInto<ProtoResp>,
        DomainResp::Error: std::fmt::Display,
    {
        let value = self.tally_traffic(checked_client, result)?;
        let proto = value
            .try_into()
            .map_err(|e| tonic::Status::internal(format!("response conversion failed: {e}")))?;
        Ok(tonic::Response::new(proto))
    }

    /// Tallies traffic per stream item and maps each domain item into its
    /// proto equivalent. Each item carries its own business-logic Weight,
    /// which feeds the spam-policy axis of the traffic controller, and
    /// `item_error` returns the error an item reports, which feeds the error
    /// policy. Top-level errors are tallied once at stream creation.
    fn post_handle_stream<S, DomainItem, ProtoItem>(
        &self,
        checked_client: Option<CheckedClient>,
        result: Result<S, tonic::Status>,
        item_error: fn(&DomainItem) -> Option<IotaError>,
    ) -> Result<tonic::Response<StreamResponse<ProtoItem>>, tonic::Status>
    where
        S: tokio_stream::Stream<Item = Result<(DomainItem, Weight), tonic::Status>>
            + Send
            + 'static,
        DomainItem: TryInto<ProtoItem> + 'static,
        DomainItem::Error: std::fmt::Display,
        ProtoItem: 'static,
    {
        let stream = match result {
            Ok(s) => s,
            Err(status) => {
                record_tally(
                    checked_client.as_ref(),
                    Weight::zero(),
                    Some(IotaError::from(status.clone())),
                );
                return Err(status);
            }
        };

        let mapped = stream.map(move |item| {
            let (spam_weight, error, forward): (
                Weight,
                Option<IotaError>,
                Result<DomainItem, tonic::Status>,
            ) = match item {
                Ok((data, w)) => (w, item_error(&data), Ok(data)),
                Err(status) => (
                    Weight::zero(),
                    Some(IotaError::from(status.clone())),
                    Err(status),
                ),
            };
            record_tally(checked_client.as_ref(), spam_weight, error);
            forward.and_then(|v| {
                v.try_into().map_err(|e| {
                    tonic::Status::internal(format!("stream item conversion failed: {e}"))
                })
            })
        });
        Ok(tonic::Response::new(Box::pin(mapped)))
    }
}

fn make_tonic_request_for_testing<T>(message: T) -> tonic::Request<T> {
    // simulate a TCP connection, which would have added extensions to
    // the request object that would be used downstream
    let mut request = tonic::Request::new(message);
    let tcp_connect_info = tonic::transport::server::TcpConnectInfo {
        local_addr: None,
        remote_addr: Some(SocketAddr::new([127, 0, 0, 1].into(), 0)),
    };
    request.extensions_mut().insert(tcp_connect_info);
    request
}

// TODO(#11095): refine error-to-weight mapping.
pub(super) fn normalize(err: &IotaError) -> Weight {
    match err {
        IotaError::UserInput {
            error:
                UserInputError::IncorrectUserSignature { .. }
                | UserInputError::MoveAuthenticatorNotFound { .. }
                | UserInputError::UnableToGetMoveAuthenticatorId { .. }
                | UserInputError::InvalidAuthenticatorFunctionRefField { .. }
                | UserInputError::PackageIsInMoveAuthenticatorInput { .. }
                | UserInputError::AddressOwnedIsInMoveAuthenticatorInput { .. }
                | UserInputError::ObjectOwnedIsInMoveAuthenticatorInput { .. }
                | UserInputError::MutableSharedIsInMoveAuthenticatorInput { .. }
                | UserInputError::RandomnessStateIsInMoveAuthenticatorInput { .. },
        } => Weight::one(),
        IotaError::InvalidSignature { .. }
        | IotaError::SignerSignatureAbsent { .. }
        | IotaError::SignerSignatureNumberMismatch { .. }
        | IotaError::IncorrectSigner { .. }
        | IotaError::UnknownSigner { .. }
        | IotaError::WrongEpoch { .. }
        | IotaError::MoveAuthenticatorExecutionFailure { .. }
        | IotaError::InvalidMoveAuthenticatorDigest
        | IotaError::InvalidAuthenticator => Weight::one(),
        _ => Weight::zero(),
    }
}

/// Records a single traffic tally. No-op if traffic control is disabled, or
/// if an allow rule serves the client, or if dry run serves a request that the
/// node would refuse, since no policy counts such a client.
fn record_tally(
    checked_client: Option<&CheckedClient>,
    spam_weight: Weight,
    error: Option<IotaError>,
) {
    let Some(checked_client) = checked_client else {
        return;
    };
    checked_client.tally(
        spam_weight,
        error.map(|e| {
            let error_type = String::from(e.as_ref());
            let error_weight = normalize(&e);
            (error_weight, error_type)
        }),
    );
}

/// The client that the traffic controller resolved for a request, which
/// `handle_with_decoration!` adds to the request extensions of a handler.
#[derive(Clone, Copy)]
pub(crate) struct ResolvedClientIp(pub(crate) std::net::IpAddr);

/// Implements generic pre- and post-processing. Since this is on the critical
/// path, any heavy lifting should be done in a separate non-blocking task
/// unless it is necessary to override the return value.
#[macro_export]
macro_rules! handle_with_decoration {
    ($self:ident, $func_name:ident, $request:ident) => {{
        if $self.traffic_controller.is_none() {
            return $self.$func_name($request).await.map(|(result, _)| result);
        }

        // Return early if the client is refused.
        let checked_client = $self.check_traffic(&$request)?;
        let mut $request = $request;
        if let Some(client) = checked_client.as_ref().and_then(|client| client.ip()) {
            $request
                .extensions_mut()
                .insert($crate::authority_server::ResolvedClientIp(client));
        }

        // handle traffic tallying
        let wrapped_response = $self.$func_name($request).await;
        $self.tally_traffic(checked_client, wrapped_response)
    }};
}

#[cfg(test)]
mod client_ip_forwarding_tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use iota_traffic_controller::parse_ip;

    use crate::authority_client::insert_metadata;

    /// Verifies that `insert_metadata` on the client side sets the
    /// `x-forwarded-for` header such that the server-side parsing of a
    /// forwarder entry extracts the correct IP address.
    #[test]
    fn client_ip_round_trip_via_x_forwarded_for() {
        let client_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)), 9000);

        // Client side: build a tonic request and inject metadata.
        let mut request = tonic::Request::new(());
        insert_metadata(&mut request, Some(client_addr));

        // Server side: extract the x-forwarded-for header and parse it as a
        // forwarder entry does.
        let header = request
            .metadata()
            .get("x-forwarded-for")
            .expect("x-forwarded-for should be set");
        let header_val = header.to_str().unwrap();
        let header_contents: Vec<&str> = header_val.split(',').map(str::trim).collect();

        // One hop takes the last entry.
        let num_hops: usize = 1;
        let client_ip = header_contents[header_contents.len() - num_hops];
        let extracted_ip = parse_ip(client_ip);

        assert_eq!(
            extracted_ip,
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)))
        );
    }

    /// Verifies that when no client_addr is provided, no header is set.
    #[test]
    fn no_client_addr_means_no_forwarded_header() {
        let mut request = tonic::Request::new(());
        insert_metadata(&mut request, None);

        assert!(request.metadata().get("x-forwarded-for").is_none());
    }

    /// Verify that parse_ip (used server-side) correctly parses both IP-only
    /// and IP:port formats from the forwarded header.
    #[test]
    fn parse_ip_handles_socket_addr_format() {
        // insert_metadata writes SocketAddr format (ip:port)
        assert_eq!(
            parse_ip("192.168.1.100:9000"),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)))
        );
        // Also works with plain IP
        assert_eq!(
            parse_ip("10.0.0.1"),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
        );
    }
}

#[cfg(test)]
mod traffic_tally_tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        sync::Arc,
    };

    use iota_network::{
        api::{self, Validator, ValidatorV2},
        tonic,
    };
    use iota_traffic_controller::{
        ClientRefused, TrafficController, log_capture::capture_plain_async,
        metrics::TrafficControllerMetrics,
    };
    use iota_types::{
        error::IotaError,
        messages_grpc::SystemStateRequest,
        traffic_control::{
            AccessRule, AccessRuleAction, AccessRules, Forwarder, PolicyConfig, PolicyType, Weight,
        },
    };

    use super::{
        ResolvedClientIp, ValidatorService, ValidatorServiceMetrics,
        make_tonic_request_for_testing, record_tally, soft_lock::PreConsensusSoftLocks,
    };
    use crate::{
        authority::test_authority_builder::TestAuthorityBuilder,
        consensus_adapter::ConsensusAdapter, handle_with_decoration,
    };

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    /// The client that a request from [`make_tonic_request_for_testing`] comes
    /// from.
    fn test_request_client() -> IpAddr {
        make_tonic_request_for_testing(())
            .remote_addr()
            .expect("the test request has a peer address")
            .ip()
    }

    /// A validator service on a test authority, with a traffic controller that
    /// runs `policy_config`. It is built as [`ValidatorService::new`] builds
    /// it, with this traffic controller in place of the one of the authority.
    async fn validator_service(
        policy_config: PolicyConfig,
    ) -> (
        ValidatorService,
        Arc<TrafficController>,
        Arc<TrafficControllerMetrics>,
    ) {
        let state = TestAuthorityBuilder::new().build().await;
        let traffic_controller_metrics = Arc::new(TrafficControllerMetrics::new_for_tests());
        let traffic_controller = Arc::new(TrafficController::init(
            policy_config,
            traffic_controller_metrics.clone(),
        ));
        let service = ValidatorService {
            consensus_adapter: Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
                state.name,
            )),
            state,
            metrics: Arc::new(ValidatorServiceMetrics::new_for_tests()),
            traffic_controller: Some(traffic_controller.clone()),
            soft_locks: Arc::new(PreConsensusSoftLocks::new()),
        };
        (service, traffic_controller, traffic_controller_metrics)
    }

    /// A policy config whose spam policy blocks a client on its first tallied
    /// request, outside dry run, and that serves `allowed` without a tally.
    fn blocking_on_the_first_request(allowed: Option<IpAddr>) -> PolicyConfig {
        PolicyConfig {
            spam_policy_type: PolicyType::TestNConnIP(1),
            spam_sample_rate: Weight::one(),
            dry_run: false,
            access_rules: AccessRules {
                rules: allowed
                    .map(|allowed| AccessRule {
                        action: AccessRuleAction::Allow,
                        network: allowed.to_string(),
                    })
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A validator service whose traffic controller blocks a client on its
    /// first tallied request and serves `allowed` without a tally.
    async fn validator_service_allowing(
        allowed: IpAddr,
    ) -> (ValidatorService, Arc<TrafficController>) {
        let (service, traffic_controller, _) =
            validator_service(blocking_on_the_first_request(Some(allowed))).await;
        (service, traffic_controller)
    }

    /// A request for the system state as [`make_tonic_request_for_testing`]
    /// makes it, with `header` as its `x-forwarded-for` value, built over the
    /// raw bytes so that a test can send what the gRPC metadata API refuses.
    fn system_state_request_forwarded_for(header: &[u8]) -> tonic::Request<SystemStateRequest> {
        let mut request = tonic::Request::from_http(
            tonic::codegen::http::Request::builder()
                .header(
                    "x-forwarded-for",
                    tonic::codegen::http::HeaderValue::from_bytes(header)
                        .expect("a valid header value"),
                )
                .body(SystemStateRequest { _unused: false })
                .expect("a valid request"),
        );
        request.extensions_mut().insert(
            make_tonic_request_for_testing(())
                .extensions()
                .get::<tonic::transport::server::TcpConnectInfo>()
                .cloned()
                .expect("the test request has connection info"),
        );
        request
    }

    /// A listed forwarder names the user that a validator charges, on the
    /// decorated handlers and on `pre_handle`, as on every other server: the
    /// first request of the user blocks the user, a request that names
    /// another user is served, and a request with no header is a request of
    /// the forwarder, which its first request blocks.
    #[tokio::test]
    async fn a_validator_charges_the_user_that_a_listed_forwarder_names() {
        let forwarder = test_request_client();
        let mut policy_config = blocking_on_the_first_request(None);
        policy_config.access_rules.forwarders = vec![Forwarder::new(forwarder.to_string())];
        let (service, traffic_controller, traffic_controller_metrics) =
            validator_service(policy_config).await;
        let user = "198.51.100.7";
        let get_system_state = |header: &[u8]| {
            service.get_system_state_object(system_state_request_forwarded_for(header))
        };
        get_system_state(user.as_bytes())
            .await
            .expect("the first request of the user is served");
        let refused = get_system_state(user.as_bytes())
            .await
            .expect_err("the user is blocked");
        assert_eq!(refused.message(), "Too many requests", "{refused}");
        get_system_state(b"198.51.100.8")
            .await
            .expect("another user is served");
        let no_header_request = || {
            service.get_system_state_object(make_tonic_request_for_testing(SystemStateRequest {
                _unused: false,
            }))
        };
        no_header_request()
            .await
            .expect("the first request of the forwarder with no header is served");
        let refused = no_header_request()
            .await
            .expect_err("the forwarder is blocked, as the client of its own request");
        assert_eq!(refused.message(), "Too many requests", "{refused}");
        get_system_state(b"198.51.100.9")
            .await
            .expect("a user that the blocked forwarder names is served");
        assert_eq!(
            traffic_controller_metrics.unresolved_client_requests.get(),
            0
        );
        assert!(traffic_controller.check(&Some(forwarder), &None).is_err());
        assert!(
            traffic_controller
                .check(&Some(user.parse().unwrap()), &None)
                .is_err()
        );

        // `pre_handle`, which the other handlers go through, resolves the
        // user too: the same user is refused before the request converts.
        let mut status_request = make_tonic_request_for_testing(api::GetTxStatusRequest {
            queries: vec![api::TxStatusQuery::default()],
        });
        status_request
            .metadata_mut()
            .insert("x-forwarded-for", user.parse().unwrap());
        let refused = service
            .get_tx_status(status_request)
            .await
            .err()
            .expect("the blocked user is refused");
        assert_eq!(refused.message(), "Too many requests", "{refused}");
    }

    /// A peer that no forwarder lists is charged by its connection address,
    /// whatever its `x-forwarded-for` says, so it cannot pose as another
    /// client. Positive control: the same header from a listed forwarder
    /// names the user.
    #[tokio::test]
    async fn a_validator_ignores_the_header_of_a_peer_that_is_no_forwarder() {
        let (service, traffic_controller, _) =
            validator_service(blocking_on_the_first_request(None)).await;
        let get_system_state = |header: &[u8]| {
            service.get_system_state_object(system_state_request_forwarded_for(header))
        };
        get_system_state(b"198.51.100.7")
            .await
            .expect("the first request of the peer is served");
        let refused = get_system_state(b"198.51.100.8")
            .await
            .expect_err("the peer is blocked, whoever it names");
        assert_eq!(refused.message(), "Too many requests", "{refused}");
        assert!(
            traffic_controller
                .check(&Some("198.51.100.7".parse().unwrap()), &None)
                .is_ok()
        );
    }

    /// A selected entry that is not valid UTF-8, and a request with no peer
    /// address, are refused with `INVALID_ARGUMENT` and the whole text of the
    /// cause. The node counts only the missing peer address, in its own
    /// metric. The gauge of the proxy depth reads the entries that are text.
    #[tokio::test]
    async fn a_validator_refuses_an_unreadable_entry_and_a_missing_peer() {
        for dry_run in [false, true] {
            refuses_an_unreadable_entry_and_a_missing_peer(dry_run).await;
        }
    }

    /// The refusals of [`a_validator_refuses_an_unreadable_entry_and_a_missing_peer`],
    /// with dry run on or off.
    async fn refuses_an_unreadable_entry_and_a_missing_peer(dry_run: bool) {
        let forwarder = test_request_client();
        let mut policy_config = blocking_on_the_first_request(None);
        policy_config.dry_run = dry_run;
        policy_config.access_rules.forwarders = vec![Forwarder::new(forwarder.to_string())];
        let (service, ..) = validator_service(policy_config).await;

        let status = service
            .get_system_state_object(system_state_request_forwarded_for(b"10.0.0.1, \x80"))
            .await
            .expect_err("the node refuses an unreadable selected entry");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "The x-forwarded-for entry this node selects is not valid UTF-8."
        );
        assert_eq!(service.metrics.connection_ip_not_found.get(), 0);
        assert_eq!(service.metrics.x_forwarded_for_num_hops.get(), 1.0);

        let status = service
            .get_system_state_object(tonic::Request::new(SystemStateRequest { _unused: false }))
            .await
            .expect_err("the node refuses a request with no peer address");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "The request carries no peer address. Check the transport."
        );
        assert_eq!(service.metrics.connection_ip_not_found.get(), 1);
    }

    /// A validator logs one line for three requests that it refuses for an
    /// unreadable entry, the rate-limited warning of the traffic controller,
    /// and no error line of its own. A missing peer address has no such
    /// warning, so each request logs its error line.
    #[tokio::test]
    async fn three_refused_requests_log_one_line_for_an_unreadable_entry_and_three_for_a_missing_peer()
     {
        let forwarder = test_request_client();
        let mut policy_config = blocking_on_the_first_request(None);
        policy_config.access_rules.forwarders = vec![Forwarder::new(forwarder.to_string())];
        let (service, ..) = validator_service(policy_config).await;

        let (statuses, log) = capture_plain_async(async {
            let mut statuses = Vec::new();
            for _ in 0..3 {
                statuses.push(
                    service
                        .get_system_state_object(system_state_request_forwarded_for(
                            b"10.0.0.1, \x80",
                        ))
                        .await,
                );
            }
            statuses
        })
        .await;
        assert!(statuses.iter().all(|status| {
            status
                .as_ref()
                .err()
                .is_some_and(|status| status.code() == tonic::Code::InvalidArgument)
        }));
        let [line] = log.lines().try_into().unwrap();
        assert!(
            line.ends_with(
                " WARN iota_traffic_controller::client_access: The forwarder 127.0.0.1 sent an \
                 entry in x-forwarded-for that is not valid UTF-8. The node refuses the request"
            ),
            "{line}"
        );

        let ((), log) = capture_plain_async(async {
            for _ in 0..3 {
                service
                    .get_system_state_object(tonic::Request::new(SystemStateRequest {
                        _unused: false,
                    }))
                    .await
                    .expect_err("the node refuses a request with no peer address");
            }
        })
        .await;
        let lines = log.lines();
        assert_eq!(lines.len(), 3, "{lines:#?}");
        for line in lines {
            assert!(
                line.ends_with(
                    " ERROR iota_core::authority_server: The request carries no peer address. \
                     Check the transport."
                ),
                "{line}"
            );
        }
    }

    /// A deny rule for the forwarder refuses the requests that it forwards,
    /// and under dry run, the shipped default, the node serves them.
    #[tokio::test]
    async fn the_deny_rule_of_a_forwarder_refuses_its_users_only_outside_dry_run() {
        for dry_run in [false, true] {
            let forwarder = test_request_client();
            let mut policy_config = blocking_on_the_first_request(None);
            policy_config.dry_run = dry_run;
            policy_config.access_rules.forwarders = vec![Forwarder::new(forwarder.to_string())];
            policy_config.access_rules.rules = vec![AccessRule {
                action: AccessRuleAction::Deny,
                network: forwarder.to_string(),
            }];
            let (service, ..) = validator_service(policy_config).await;
            let served = service
                .get_system_state_object(system_state_request_forwarded_for(b"198.51.100.7"))
                .await;
            assert_eq!(served.is_ok(), dry_run, "dry run {dry_run}: {served:?}");
            if !dry_run {
                assert_eq!(served.unwrap_err().message(), "Too many requests");
            }
        }
    }

    /// A validator whose policy config comes from the YAML of a node config
    /// that lists a forwarder, and that is built as the node builds it (an
    /// authority state, then [`ValidatorService::new`]), takes the users that
    /// the forwarder names as the clients.
    #[tokio::test]
    async fn a_validator_built_from_a_config_that_lists_a_forwarder_charges_the_users() {
        let forwarder = test_request_client();
        let policy_config: PolicyConfig = serde_yaml::from_str(&format!(
            "access-rules:\n  forwarders:\n    - network: \"{forwarder}\"\ndry-run: false\n"
        ))
        .unwrap();
        let policy_config = PolicyConfig {
            spam_policy_type: PolicyType::TestNConnIP(1),
            spam_sample_rate: Weight::one(),
            ..policy_config
        };
        let state = TestAuthorityBuilder::new()
            .with_policy_config(policy_config)
            .build()
            .await;
        let service = ValidatorService::new(
            state.clone(),
            Arc::new(ConsensusAdapter::new_for_testing_with_authority_name(
                state.name,
            )),
            Arc::new(ValidatorServiceMetrics::new_for_tests()),
            Arc::new(PreConsensusSoftLocks::new()),
        );
        let get_system_state = |header: &[u8]| {
            service.get_system_state_object(system_state_request_forwarded_for(header))
        };
        get_system_state(b"198.51.100.7")
            .await
            .expect("the first request of the user is served");
        let refused = get_system_state(b"198.51.100.7")
            .await
            .expect_err("the user is blocked");
        assert_eq!(refused.message(), "Too many requests", "{refused}");
        get_system_state(b"198.51.100.8")
            .await
            .expect("another user behind the same load balancer is served");
    }

    /// The handlers that `handle_with_decoration!` wraps see the client that
    /// the traffic controller resolved for the request, the user that a
    /// forwarder names, and not the address of the connection. Without traffic
    /// control, the request has no resolved client.
    #[tokio::test]
    async fn a_decorated_handler_sees_the_client_that_the_traffic_controller_resolved() {
        let forwarder = test_request_client();
        let mut policy_config = blocking_on_the_first_request(None);
        policy_config.access_rules.forwarders = vec![Forwarder::new(forwarder.to_string())];
        let (service, ..) = validator_service(policy_config).await;
        let client = service
            .resolved_client_for_testing(system_state_request_forwarded_for(b"198.51.100.7"))
            .await
            .unwrap();
        assert_eq!(client, Some("198.51.100.7".parse().unwrap()));
        let client = service
            .resolved_client_for_testing(make_tonic_request_for_testing(SystemStateRequest {
                _unused: false,
            }))
            .await
            .unwrap();
        assert_eq!(client, Some(forwarder));
    }

    impl ValidatorService {
        /// The client that a handler behind `handle_with_decoration!` finds in
        /// the extensions of `request`.
        async fn resolved_client_for_testing(
            &self,
            request: tonic::Request<SystemStateRequest>,
        ) -> Result<Option<IpAddr>, tonic::Status> {
            handle_with_decoration!(self, resolved_client_for_testing_impl, request)
        }

        async fn resolved_client_for_testing_impl(
            &self,
            request: tonic::Request<SystemStateRequest>,
        ) -> Result<(Option<IpAddr>, Weight), tonic::Status> {
            Ok((
                request
                    .extensions()
                    .get::<ResolvedClientIp>()
                    .map(|client| client.0),
                Weight::one(),
            ))
        }
    }

    /// A handler that `handle_with_decoration!` wraps does not tally a client
    /// that an allow rule serves, so no policy blocks the client.
    #[tokio::test]
    async fn a_decorated_handler_does_not_tally_an_allowed_client() {
        let client = test_request_client();
        let (service, traffic_controller) = validator_service_allowing(client).await;
        let get_system_state = || {
            service.get_system_state_object(make_tonic_request_for_testing(SystemStateRequest {
                _unused: false,
            }))
        };
        for _ in 0..3 {
            get_system_state()
                .await
                .expect("the node serves an allowed client");
        }
        traffic_controller
            .remove_access_rule(AccessRuleAction::Allow, &client.to_string())
            .unwrap();

        // Without the rule, one request blocks the client.
        get_system_state()
            .await
            .expect("the client is not blocked yet");
        assert_eq!(
            traffic_controller.check(&Some(client), &None).unwrap_err(),
            ClientRefused
        );
    }

    /// `pre_handle` does not tally a client that an allow rule serves. It
    /// tallies a request that does not convert, such as a status query
    /// without a digest.
    #[tokio::test]
    async fn pre_handle_does_not_tally_an_allowed_client() {
        let client = test_request_client();
        let (service, traffic_controller) = validator_service_allowing(client).await;
        let get_tx_status_without_digest = || async {
            service
                .get_tx_status(make_tonic_request_for_testing(api::GetTxStatusRequest {
                    queries: vec![api::TxStatusQuery::default()],
                }))
                .await
                .err()
                .expect("a status query without a digest does not convert")
        };
        for _ in 0..3 {
            let status = get_tx_status_without_digest().await;
            assert_eq!(status.code(), tonic::Code::Internal, "{status}");
        }
        traffic_controller
            .remove_access_rule(AccessRuleAction::Allow, &client.to_string())
            .unwrap();

        // Without the rule, one request blocks the client.
        let status = get_tx_status_without_digest().await;
        assert_eq!(status.code(), tonic::Code::Internal, "{status}");
        assert_eq!(
            traffic_controller.check(&Some(client), &None).unwrap_err(),
            ClientRefused
        );
    }

    /// A request from a client that an allow rule serves is not tallied, so
    /// an error policy that blocks on the first error does not block it.
    #[tokio::test]
    async fn an_allowed_client_is_not_tallied() {
        let traffic_controller =
            std::sync::Arc::new(TrafficController::init_for_test(PolicyConfig {
                error_policy_type: PolicyType::TestNConnIP(1),
                dry_run: false,
                access_rules: AccessRules {
                    rules: vec![AccessRule {
                        action: AccessRuleAction::Allow,
                        network: CLIENT.to_string(),
                    }],
                    ..Default::default()
                },
                ..Default::default()
            }));
        let checked_client = traffic_controller.check(&Some(CLIENT), &None).unwrap();

        record_tally(
            Some(&checked_client),
            Weight::one(),
            Some(IotaError::InvalidAuthenticator),
        );
        traffic_controller
            .remove_access_rule(AccessRuleAction::Allow, &CLIENT.to_string())
            .unwrap();
        traffic_controller
            .check(&Some(CLIENT), &None)
            .expect("the allowed client was not tallied, so it is not blocked");

        // The same error from a client that no rule serves blocks it.
        let checked_client = traffic_controller.check(&Some(CLIENT), &None).unwrap();
        record_tally(
            Some(&checked_client),
            Weight::one(),
            Some(IotaError::InvalidAuthenticator),
        );
        assert_eq!(
            traffic_controller.check(&Some(CLIENT), &None).unwrap_err(),
            ClientRefused
        );
    }
}
