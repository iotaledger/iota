// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{net::SocketAddr, str::FromStr, sync::Arc};

use axum::{
    Router,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse as _, Response},
    routing::{delete, get, post},
};
use base64::Engine;
use humantime::parse_duration;
use iota_core::authority::AuthorityState;
use iota_sdk_types::RandomnessRound;
use iota_types::{
    base_types::AuthorityName,
    crypto::{RandomnessPartialSignature, RandomnessSignature},
    error::{IotaError, IotaResult},
    traffic_control::{
        AccessRuleChangeQuery, AccessRuleList, BlockReason, BlocklistQuery, DEFAULT_DENY_WARNING,
        DefaultAction, ManualBlockQuery, SimulationGasBalancesQuery,
        TRAFFIC_CONTROL_ACCESS_RULES_ROUTE, TRAFFIC_CONTROL_BLOCKLIST_ROUTE,
        TRAFFIC_CONTROL_CONFIG_ROUTE, TRAFFIC_CONTROL_ROUTE,
        TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE, TrafficControlReconfigParams, UnblockQuery,
    },
};
use serde::{Deserialize, Serialize};
use telemetry_subscribers::{TelemetryError, TracingHandle};
use tokio::sync::oneshot;
use tracing::info;

use crate::IotaNode;

// Example commands:
//
// Set buffer stake for current epoch 2 to 1500 basis points:
//
//   $ curl -X POST 'http://127.0.0.1:1337/set-override-buffer-stake?buffer_bps=1500&epoch=2'
//
// Clear buffer stake override for current epoch 2, use
// ProtocolConfig::buffer_stake_for_protocol_upgrade_bps:
//
//   $ curl -X POST 'http://127.0.0.1:1337/clear-override-buffer-stake?epoch=2'
//
// Vote to close epoch 2 early
//
//   $ curl -X POST 'http://127.0.0.1:1337/force-close-epoch?epoch=2'
//
// View current all capabilities from all authorities that have been received by
// this node:
//
//   $ curl 'http://127.0.0.1:1337/capabilities'
//
// View the node config (private keys will be masked):
//
//   $ curl 'http://127.0.0.1:1337/node-config'
//
// Set a time-limited tracing config. After the duration expires, tracing will
// be disabled automatically.
//
//   $ curl -X POST 'http://127.0.0.1:1337/enable-tracing?filter=info&duration=10s'
//
// Reset tracing to the TRACE_FILTER env var.
//
//   $ curl -X POST 'http://127.0.0.1:1337/reset-tracing'
//
// Get the node's randomness partial signatures for round 123.
//
//  $ curl 'http://127.0.0.1:1337/randomness-partial-sigs?round=123'
//
// Inject a randomness partial signature from another node, bypassing validity
// checks.
//
//  $ curl 'http://127.0.0.1:1337/randomness-inject-partial-sigs?authority_name=hexencodedname&round=123&sigs=base64encodedsigs'
//
// Inject a full signature from another node, bypassing validity checks.
//
//  $ curl 'http://127.0.0.1:1337/randomness-inject-full-sig?round=123&sigs=base64encodedsig'
//
// Reconfigure traffic control policy
//
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control?error_threshold=100&spam_threshold=100&dry_run=true&connection_blocklist_ttl_sec=60&proxy_blocklist_ttl_sec=60'
//
// Set the simulation gas limit; turning it on takes both values
//
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control?simulation_gas_per_sec=1000000&simulation_burst_gas=20000000'
//
// Set the default action of the access rules, `limit` or `deny`
//
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control?default_action=deny'
//
// Set the response-item and the rendered-field limits of a `freq-threshold`
// spam policy. A threshold alone turns its limit on; `enabled=false` turns a
// limit off and keeps its threshold
//
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control?response_items_threshold=2000&rendered_fields_threshold=1000'
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control?rendered_fields_enabled=false'
//
// View the traffic control settings in force, as JSON
//
//  $ curl 'http://127.0.0.1:1337/traffic-control'
//
// View the traffic control settings in force in the shape of `policy-config`,
// as JSON
//
//  $ curl 'http://127.0.0.1:1337/traffic-control/config'
//
// View, add and remove access rules, where `list` is `allow` or `deny` and
// `client` an IP address or a CIDR network
//
//  $ curl 'http://127.0.0.1:1337/traffic-control/access-rules'
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control/access-rules?list=allow&client=198.51.100.0/24'
//  $ curl -X DELETE 'http://127.0.0.1:1337/traffic-control/access-rules?list=allow&client=198.51.100.0/24'
//
// View the blocked clients, at most `limit` of them (200 by default)
//
//  $ curl 'http://127.0.0.1:1337/traffic-control/blocklist?limit=100'
//
// Block a client for `ttl_sec` seconds, and unblock it. An unblock also resets
// what the spam and error policies counted for the client and its simulation
// gas balance, also when the client had no block.
//
//  $ curl -X POST 'http://127.0.0.1:1337/traffic-control/blocklist?client=203.0.113.9&ttl_sec=3600'
//  $ curl -X DELETE 'http://127.0.0.1:1337/traffic-control/blocklist?client=203.0.113.9'
//
// View up to `top` clients with the lowest simulation gas balances, 200 by
// default
//
//  $ curl 'http://127.0.0.1:1337/traffic-control/simulation-gas-balances?top=20'
//
// Every traffic control change lasts until the node restarts.
//
// View the Prometheus metrics filter: the directives currently in effect and
// the startup directives (config with the METRICS_FILTER env var merged over
// it) that a reset restores.
//
//   $ curl 'http://127.0.0.1:1337/metrics/filters'
//
// Set the runtime override for the metrics the /metrics endpoint exposes.
// Patterns may be group names from the `metrics.groups` config section
// (`default` and `hardware` included) or raw METRICS_FILTER-style patterns.
// The override is merged over the startup directives: an override directive
// replaces the startup directive with the same pattern, and otherwise the
// most specific matching pattern decides each metric, whichever source it
// came from. A bare level (e.g. `trace`) replaces the startup directives
// entirely, exposing everything up to that level; `default=LEVEL` changes
// only the level for the metrics no other directive matches. Each POST
// starts from the startup directives again rather than stacking on the
// previous override.
//
//   $ curl -X POST 'http://127.0.0.1:1337/metrics/filters?filter=consensus=off,typed_store=warn'
//
// Drop the runtime override, restoring the startup configuration.
//
//   $ curl -X POST 'http://127.0.0.1:1337/metrics/filters/reset'

const LOGGING_ROUTE: &str = "/logging";
const TRACING_ROUTE: &str = "/enable-tracing";
const TRACING_RESET_ROUTE: &str = "/reset-tracing";
const SET_BUFFER_STAKE_ROUTE: &str = "/set-override-buffer-stake";
const CLEAR_BUFFER_STAKE_ROUTE: &str = "/clear-override-buffer-stake";
const FORCE_CLOSE_EPOCH: &str = "/force-close-epoch";
const CAPABILITIES: &str = "/capabilities";
const NODE_CONFIG: &str = "/node-config";
const RANDOMNESS_PARTIAL_SIGS_ROUTE: &str = "/randomness-partial-sigs";
const RANDOMNESS_INJECT_PARTIAL_SIGS_ROUTE: &str = "/randomness-inject-partial-sigs";
const RANDOMNESS_INJECT_FULL_SIG_ROUTE: &str = "/randomness-inject-full-sig";
const FLAMEGRAPH_ROUTE: &str = "/flamegraph";

/// Ends the response to every traffic control change.
const UNTIL_RESTART_NOTE: &str = "The change lasts until the node restarts.\n";
const METRICS_FILTER_ROUTE: &str = "/metrics/filters";
const METRICS_FILTER_RESET_ROUTE: &str = "/metrics/filters/reset";

struct AppState {
    node: Arc<IotaNode>,
    tracing_handle: TracingHandle,
}

pub async fn run_admin_server(
    node: Arc<IotaNode>,
    socket_address: SocketAddr,
    tracing_handle: TracingHandle,
) {
    let filter = tracing_handle.get_log().unwrap();
    let traffic_control_routes = traffic_control_router(node.state());

    let app_state = AppState {
        node,
        tracing_handle,
    };

    let app = Router::new()
        .route(LOGGING_ROUTE, get(get_filter))
        .route(CAPABILITIES, get(capabilities))
        .route(NODE_CONFIG, get(node_config))
        .route(LOGGING_ROUTE, post(set_filter))
        .route(
            SET_BUFFER_STAKE_ROUTE,
            post(set_override_protocol_upgrade_buffer_stake),
        )
        .route(
            CLEAR_BUFFER_STAKE_ROUTE,
            post(clear_override_protocol_upgrade_buffer_stake),
        )
        .route(FORCE_CLOSE_EPOCH, post(force_close_epoch))
        .route(TRACING_ROUTE, post(enable_tracing))
        .route(TRACING_RESET_ROUTE, post(reset_tracing))
        .route(RANDOMNESS_PARTIAL_SIGS_ROUTE, get(randomness_partial_sigs))
        .route(
            RANDOMNESS_INJECT_PARTIAL_SIGS_ROUTE,
            post(randomness_inject_partial_sigs),
        )
        .route(
            RANDOMNESS_INJECT_FULL_SIG_ROUTE,
            post(randomness_inject_full_sig),
        )
        .route(FLAMEGRAPH_ROUTE, get(flamegraph))
        .route(METRICS_FILTER_ROUTE, get(get_metrics_filter))
        .route(METRICS_FILTER_ROUTE, post(set_metrics_filter))
        .route(METRICS_FILTER_RESET_ROUTE, post(reset_metrics_filter))
        .with_state(Arc::new(app_state))
        .merge(traffic_control_routes);

    info!(
        filter =% filter,
        address =% socket_address,
        "starting admin server"
    );

    let listener = tokio::net::TcpListener::bind(&socket_address)
        .await
        .unwrap();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}

/// The routes of the admin API that read and change the traffic control of
/// `state`. `run_admin_server` serves them next to the other admin routes.
pub fn traffic_control_router(state: Arc<AuthorityState>) -> Router {
    Router::new()
        .route(TRAFFIC_CONTROL_ROUTE, post(traffic_control))
        .route(TRAFFIC_CONTROL_ROUTE, get(traffic_control_status))
        .route(TRAFFIC_CONTROL_CONFIG_ROUTE, get(traffic_control_config))
        .route(
            TRAFFIC_CONTROL_ACCESS_RULES_ROUTE,
            get(traffic_control_access_rules),
        )
        .route(
            TRAFFIC_CONTROL_ACCESS_RULES_ROUTE,
            post(add_traffic_control_access_rule),
        )
        .route(
            TRAFFIC_CONTROL_ACCESS_RULES_ROUTE,
            delete(remove_traffic_control_access_rule),
        )
        .route(
            TRAFFIC_CONTROL_BLOCKLIST_ROUTE,
            get(traffic_control_blocklist),
        )
        .route(
            TRAFFIC_CONTROL_BLOCKLIST_ROUTE,
            post(block_traffic_control_client),
        )
        .route(
            TRAFFIC_CONTROL_BLOCKLIST_ROUTE,
            delete(unblock_traffic_control_client),
        )
        .route(
            TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE,
            get(traffic_control_simulation_gas_balances),
        )
        .with_state(state)
}

#[derive(Deserialize)]
struct EnableTracing {
    // These params change the filter, and reset it after the duration expires.
    filter: Option<String>,
    duration: Option<String>,

    // Change the trace output file (if file output was enabled at program start)
    trace_file: Option<String>,

    // Change the tracing sample rate
    sample_rate: Option<f64>,
}

async fn enable_tracing(
    State(state): State<Arc<AppState>>,
    query: Query<EnableTracing>,
) -> (StatusCode, String) {
    let Query(EnableTracing {
        filter,
        duration,
        trace_file,
        sample_rate,
    }) = query;

    let mut response = Vec::new();

    if let Some(sample_rate) = sample_rate {
        state.tracing_handle.update_sampling_rate(sample_rate);
        response.push(format!("sample rate set to {sample_rate:?}"));
    }

    if let Some(trace_file) = trace_file {
        if let Err(err) = state.tracing_handle.update_trace_file(&trace_file) {
            response.push(format!("can't update trace file: {err:?}"));
            return (StatusCode::BAD_REQUEST, response.join("\n"));
        } else {
            response.push(format!("trace file set to {trace_file:?}"));
        }
    }

    let Some(filter) = filter else {
        return (StatusCode::OK, response.join("\n"));
    };

    // Duration is required if filter is set
    let Some(duration) = duration else {
        response.push("can't update filter: missing duration".into());
        return (StatusCode::BAD_REQUEST, response.join("\n"));
    };

    let Ok(duration) = parse_duration(&duration) else {
        response.push("can't update filter: invalid duration".into());
        return (StatusCode::BAD_REQUEST, response.join("\n"));
    };

    match state.tracing_handle.update_trace_filter(&filter, duration) {
        Ok(()) => {
            response.push(format!("filter set to {filter:?}"));
            response.push(format!("filter will be reset after {duration:?}"));
            (StatusCode::OK, response.join("\n"))
        }
        Err(TelemetryError::TracingDisabled) => {
            response.push("can't update filter: tracing is not enabled. to enable it, run the node with 'TRACE_FILTER' set.".into());
            (StatusCode::NOT_IMPLEMENTED, response.join("\n"))
        }
        Err(err) => {
            response.push(format!("can't update filter: {err:?}"));
            (StatusCode::BAD_REQUEST, response.join("\n"))
        }
    }
}

async fn reset_tracing(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    match state.tracing_handle.reset_trace() {
        Ok(()) => (
            StatusCode::OK,
            "tracing filter reset to TRACE_FILTER env var".into(),
        ),
        Err(TelemetryError::TracingDisabled) => (
            StatusCode::NOT_IMPLEMENTED,
            "tracing is not enabled. to enable it, run the node with 'TRACE_FILTER' set.".into(),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn get_filter(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    match state.tracing_handle.get_log() {
        Ok(filter) => (StatusCode::OK, filter),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn set_filter(
    State(state): State<Arc<AppState>>,
    new_filter: String,
) -> (StatusCode, String) {
    match state.tracing_handle.update_log(&new_filter) {
        Ok(()) => {
            info!(filter =% new_filter, "Log filter updated");
            (StatusCode::OK, "".into())
        }
        Err(err) => (StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn capabilities(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let epoch_store = state.node.state().load_epoch_store_one_call_per_task();

    let mut output = String::new();
    let capabilities = epoch_store.get_capabilities_v1();
    for capability in capabilities.unwrap_or_default() {
        output.push_str(&format!("{capability:?}\n"));
    }

    (StatusCode::OK, output)
}

async fn node_config(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let node_config = &state.node.config;

    // Note private keys will be masked
    (StatusCode::OK, format!("{node_config:#?}\n"))
}

#[derive(Deserialize)]
struct Epoch {
    epoch: u64,
}

async fn clear_override_protocol_upgrade_buffer_stake(
    State(state): State<Arc<AppState>>,
    epoch: Query<Epoch>,
) -> (StatusCode, String) {
    let Query(Epoch { epoch }) = epoch;

    match state
        .node
        .clear_override_protocol_upgrade_buffer_stake(epoch)
    {
        Ok(()) => (
            StatusCode::OK,
            "protocol upgrade buffer stake cleared\n".to_string(),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct SetBufferStake {
    buffer_bps: u64,
    epoch: u64,
}

async fn set_override_protocol_upgrade_buffer_stake(
    State(state): State<Arc<AppState>>,
    buffer_state: Query<SetBufferStake>,
) -> (StatusCode, String) {
    let Query(SetBufferStake { buffer_bps, epoch }) = buffer_state;

    match state
        .node
        .set_override_protocol_upgrade_buffer_stake(epoch, buffer_bps)
    {
        Ok(()) => (
            StatusCode::OK,
            format!("protocol upgrade buffer stake set to '{buffer_bps}'\n"),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn force_close_epoch(
    State(state): State<Arc<AppState>>,
    epoch: Query<Epoch>,
) -> (StatusCode, String) {
    let Query(Epoch {
        epoch: expected_epoch,
    }) = epoch;
    let epoch_store = state.node.state().load_epoch_store_one_call_per_task();
    let actual_epoch = epoch_store.epoch();
    if actual_epoch != expected_epoch {
        let err = IotaError::WrongEpoch {
            expected_epoch,
            actual_epoch,
        };
        return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }

    match state.node.close_epoch(&epoch_store).await {
        Ok(()) => (
            StatusCode::OK,
            "close_epoch() called successfully\n".to_string(),
        ),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct Round {
    round: u64,
}

async fn randomness_partial_sigs(
    State(state): State<Arc<AppState>>,
    round: Query<Round>,
) -> (StatusCode, String) {
    let Query(Round { round }) = round;

    let (tx, rx) = oneshot::channel();
    state
        .node
        .randomness_handle()
        .admin_get_partial_signatures(RandomnessRound::new(round), tx);

    let sigs = match rx.await {
        Ok(sigs) => sigs,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let output = format!(
        "{}\n",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sigs)
    );

    (StatusCode::OK, output)
}

#[derive(Deserialize)]
struct PartialSigsToInject {
    hex_authority_name: String,
    round: u64,
    base64_sigs: String,
}

async fn randomness_inject_partial_sigs(
    State(state): State<Arc<AppState>>,
    args: Query<PartialSigsToInject>,
) -> (StatusCode, String) {
    let Query(PartialSigsToInject {
        hex_authority_name,
        round,
        base64_sigs,
    }) = args;

    let authority_name = match AuthorityName::from_str(hex_authority_name.as_str()) {
        Ok(authority_name) => authority_name,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let sigs: Vec<u8> = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(base64_sigs) {
        Ok(sigs) => sigs,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let sigs: Vec<RandomnessPartialSignature> = match bcs::from_bytes(&sigs) {
        Ok(sigs) => sigs,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let (tx_result, rx_result) = oneshot::channel();
    state
        .node
        .randomness_handle()
        .admin_inject_partial_signatures(
            authority_name,
            RandomnessRound::new(round),
            sigs,
            tx_result,
        );

    match rx_result.await {
        Ok(Ok(())) => (StatusCode::OK, "partial signatures injected\n".to_string()),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct FullSigToInject {
    round: u64,
    base64_sig: String,
}

async fn randomness_inject_full_sig(
    State(state): State<Arc<AppState>>,
    args: Query<FullSigToInject>,
) -> (StatusCode, String) {
    let Query(FullSigToInject { round, base64_sig }) = args;

    let sig: Vec<u8> = match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(base64_sig) {
        Ok(sig) => sig,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let sig: RandomnessSignature = match bcs::from_bytes(&sig) {
        Ok(sig) => sig,
        Err(err) => return (StatusCode::BAD_REQUEST, err.to_string()),
    };

    let (tx_result, rx_result) = oneshot::channel();
    state.node.randomness_handle().admin_inject_full_signature(
        RandomnessRound::new(round),
        sig,
        tx_result,
    );

    match rx_result.await {
        Ok(Ok(())) => (StatusCode::OK, "full signature injected\n".to_string()),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct Flamegraph {
    /// Toggle SVG response, otherwise return nested set model for Grafana.
    #[serde(default)]
    svg: bool,
    /// SVG width in pixels (when missing or set to 0 will default to 1920).
    #[serde(default)]
    width: usize,
    /// Select still running call graphs.
    #[serde(default)]
    running: bool,
    /// Select already completed call graphs.
    #[serde(default)]
    completed: bool,
    /// Select call graph with the given ID.
    #[serde(default)]
    graph_id: String,
    /// Use memory allocations as span measure rather than duration.
    #[serde(default)]
    mem: bool,
}

async fn flamegraph(State(state): State<Arc<AppState>>, query: Query<Flamegraph>) -> Response {
    if let Some(sub) = state.tracing_handle.get_flamegraph() {
        let Query(Flamegraph {
            svg,
            width,
            mut running,
            mut completed,
            graph_id,
            mem,
        }) = query;
        if !running && !completed {
            running = true;
            completed = true;
        }
        if svg {
            #[cfg(not(all(feature = "flamegraph-alloc", nightly)))]
            {
                if mem {
                    return (
                        StatusCode::BAD_REQUEST,
                        "memory flamegraphs are not supported (re-run iota-node with 'flamegraph-alloc' feature enabled and on nightly Rust toolchain)",
                    )
                        .into_response();
                }
            }

            // draw an svg
            let width = if width == 0 { Some(1920) } else { Some(width) };
            let config = telemetry_subscribers::flamegraph::SvgConfig {
                width,
                #[cfg(all(feature = "flamegraph-alloc", nightly))]
                measure_mem: mem,
                ..Default::default()
            };
            let svg = if !graph_id.is_empty() {
                sub.get_svg(&graph_id, running, completed, &config)
            } else {
                sub.get_combined_svg("iota-node", running, completed, &config)
            };
            if let Some(svg) = svg {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        axum::http::header::HeaderValue::from_static("image/svg+xml"),
                    )],
                    svg.into_string(),
                )
                    .into_response()
            } else {
                (StatusCode::NOT_FOUND, "Flamegraphs not found\n").into_response()
            }
        } else {
            // default nested set model for grafana
            let nested_frames = if !graph_id.is_empty() {
                sub.get_nested_set(&graph_id, running, completed)
            } else {
                sub.get_nested_sets("iota-node", running, completed)
            };
            if !nested_frames.is_empty() {
                axum::Json(nested_frames).into_response()
            } else {
                (StatusCode::NOT_FOUND, "Flamegraphs not found\n").into_response()
            }
        }
    } else {
        (
            StatusCode::NOT_FOUND,
            "Flamegraphs are not enabled (re-run iota-node with TRACE_FLAMEGRAPH=1)\n",
        )
            .into_response()
    }
}

async fn traffic_control(
    State(state): State<Arc<AuthorityState>>,
    Query(params): Query<TrafficControlReconfigParams>,
) -> (StatusCode, String) {
    traffic_control_response(&state, params).await
}

async fn traffic_control_response(
    state: &AuthorityState,
    params: TrafficControlReconfigParams,
) -> (StatusCode, String) {
    let sets_default_deny = params.default_action == Some(DefaultAction::Deny);
    let settings_before = state.traffic_control_settings().ok();
    match state
        .reconfigure_traffic_control(params.clone())
        .await
        .inspect(|settings| {
            if settings_before.as_ref() != Some(settings) {
                info!(settings =? params, "Traffic control settings updated");
            }
        }) {
        Ok(updated_state) => (
            StatusCode::OK,
            format!(
                "Traffic control configured with:\n\
                 Error threshold: {:?}\n\
                 Spam threshold: {:?}\n\
                 Dry run: {:?}\n\
                 Connection blocklist TTL sec: {:?}\n\
                 Proxy blocklist TTL sec: {:?}\n\
                 Simulation gas per sec: {:?}\n\
                 Simulation burst gas: {:?}\n\
                 Default action: {:?}\n\
                 Response items threshold: {:?}\n\
                 Response items enabled: {:?}\n\
                 Rendered fields threshold: {:?}\n\
                 Rendered fields enabled: {:?}\n\
                 {}{UNTIL_RESTART_NOTE}",
                updated_state.error_threshold,
                updated_state.spam_threshold,
                updated_state.dry_run,
                updated_state.connection_blocklist_ttl_sec,
                updated_state.proxy_blocklist_ttl_sec,
                updated_state.simulation_gas_per_sec,
                updated_state.simulation_burst_gas,
                updated_state.default_action,
                updated_state.response_items_threshold,
                updated_state.response_items_enabled,
                updated_state.rendered_fields_threshold,
                updated_state.rendered_fields_enabled,
                if sets_default_deny {
                    format!("Warning: {DEFAULT_DENY_WARNING}\n")
                } else {
                    String::new()
                },
            ),
        ),
        Err(err) => error_response(err),
    }
}

/// A JSON response with `result`, or the error.
fn json_response<T: Serialize>(result: IotaResult<T>) -> Response {
    match result {
        Ok(value) => axum::Json(value).into_response(),
        Err(err) => error_response(err).into_response(),
    }
}

/// A text response to a change, or the error.
fn change_response(result: IotaResult<String>) -> (StatusCode, String) {
    match result {
        Ok(message) => (StatusCode::OK, format!("{message}\n{UNTIL_RESTART_NOTE}")),
        Err(err) => error_response(err),
    }
}

/// `message`, then each note on a line of its own.
fn with_notes(message: String, notes: Vec<String>) -> String {
    std::iter::once(message)
        .chain(notes)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `400 Bad Request` for a request the node rejects, otherwise `500`.
fn error_response(err: IotaError) -> (StatusCode, String) {
    let status = if matches!(err, IotaError::InvalidAdminRequest(_)) {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, format!("{err}\n"))
}

/// The query of a traffic control route that takes no parameters.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoQueryParameters {}

/// The traffic control settings in force, as JSON. Rejects every query
/// parameter.
async fn traffic_control_status(
    State(state): State<Arc<AuthorityState>>,
    query: Result<Query<NoQueryParameters>, QueryRejection>,
) -> Response {
    traffic_control_status_response(&state, query.map(|_| ()))
}

fn traffic_control_status_response(
    state: &AuthorityState,
    query: Result<(), QueryRejection>,
) -> Response {
    if let Err(rejection) = query {
        return (
            StatusCode::BAD_REQUEST,
            format!(
                "{}; use POST to change the settings\n",
                rejection.body_text()
            ),
        )
            .into_response();
    }
    json_response(state.traffic_control_status())
}

async fn traffic_control_config(
    State(state): State<Arc<AuthorityState>>,
    _: Query<NoQueryParameters>,
) -> Response {
    traffic_control_config_response(&state)
}

fn traffic_control_config_response(state: &AuthorityState) -> Response {
    json_response(state.traffic_control_policy_config())
}

async fn traffic_control_access_rules(
    State(state): State<Arc<AuthorityState>>,
    _: Query<NoQueryParameters>,
) -> Response {
    traffic_control_access_rules_response(&state)
}

fn traffic_control_access_rules_response(state: &AuthorityState) -> Response {
    json_response(state.traffic_control_access_rules())
}

/// The name of `list` in the admin API.
fn list_name(list: AccessRuleList) -> &'static str {
    match list {
        AccessRuleList::Allow => "allow",
        AccessRuleList::Deny => "deny",
    }
}

async fn add_traffic_control_access_rule(
    State(state): State<Arc<AuthorityState>>,
    Query(change): Query<AccessRuleChangeQuery>,
) -> (StatusCode, String) {
    add_traffic_control_access_rule_response(&state, change)
}

fn add_traffic_control_access_rule_response(
    state: &AuthorityState,
    AccessRuleChangeQuery { list, client }: AccessRuleChangeQuery,
) -> (StatusCode, String) {
    let list_name = list_name(list);
    change_response(
        state
            .add_traffic_control_access_rule(list, &client)
            .and_then(|change| Ok((change, state.traffic_control_access_rule_name(&client)?)))
            .inspect(|(change, client)| {
                if change.outcome {
                    info!(
                        list =% list_name,
                        network =% client,
                        "Traffic control access rule added"
                    );
                }
            })
            .map(|(change, client)| {
                let message = match change.outcome {
                    true => format!("Added {client} to the {list_name} rules."),
                    false => format!("The {list_name} rules already hold {client}."),
                };
                with_notes(message, change.notes)
            }),
    )
}

async fn remove_traffic_control_access_rule(
    State(state): State<Arc<AuthorityState>>,
    Query(change): Query<AccessRuleChangeQuery>,
) -> (StatusCode, String) {
    remove_traffic_control_access_rule_response(&state, change)
}

fn remove_traffic_control_access_rule_response(
    state: &AuthorityState,
    AccessRuleChangeQuery { list, client }: AccessRuleChangeQuery,
) -> (StatusCode, String) {
    let list_name = list_name(list);
    change_response(
        state
            .remove_traffic_control_access_rule(list, &client)
            .and_then(|change| Ok((change, state.traffic_control_access_rule_name(&client)?)))
            .inspect(|(change, client)| {
                if change.outcome {
                    info!(
                        list =% list_name,
                        network =% client,
                        "Traffic control access rule removed"
                    );
                }
            })
            .map(|(change, client)| {
                let message = match change.outcome {
                    true => format!("Removed {client} from the {list_name} rules."),
                    false => format!("The {list_name} rules do not hold {client}."),
                };
                with_notes(message, change.notes)
            }),
    )
}

async fn traffic_control_blocklist(
    State(state): State<Arc<AuthorityState>>,
    Query(query): Query<BlocklistQuery>,
) -> Response {
    traffic_control_blocklist_response(&state, query)
}

fn traffic_control_blocklist_response(
    state: &AuthorityState,
    BlocklistQuery { limit }: BlocklistQuery,
) -> Response {
    const DEFAULT_BLOCKLIST_LIMIT: usize = 200;
    json_response(state.traffic_control_blocklist(limit.unwrap_or(DEFAULT_BLOCKLIST_LIMIT)))
}

async fn block_traffic_control_client(
    State(state): State<Arc<AuthorityState>>,
    Query(query): Query<ManualBlockQuery>,
) -> (StatusCode, String) {
    block_traffic_control_client_response(&state, query)
}

fn block_traffic_control_client_response(
    state: &AuthorityState,
    ManualBlockQuery { client, ttl_sec }: ManualBlockQuery,
) -> (StatusCode, String) {
    change_response(
        state
            .block_traffic_control_client(&client, ttl_sec)
            .map(|block| {
                let dry_run_note = if state.traffic_control_dry_run().unwrap_or(false) {
                    " Dry run is on, so the node still serves it."
                } else {
                    ""
                };
                // Every accepted manual block sets the manual block of the client.
                info!(client =% block.client, ttl_sec, "Traffic control client blocked");
                let new_block_is_in_force =
                    block.reason == BlockReason::Manual && block.seconds_left <= ttl_sec;
                if new_block_is_in_force {
                    format!(
                        "Blocked {} for {} seconds.{dry_run_note}",
                        block.client, block.seconds_left
                    )
                } else {
                    let manual_block_end = match block.manual_seconds_left {
                        Some(manual) if manual != block.seconds_left => {
                            format!(" The manual block ends in {manual} seconds.")
                        }
                        _ => String::new(),
                    };
                    format!(
                        "{} keeps the longer block in force: {} seconds left, with the reason \
                         {}.{manual_block_end}{dry_run_note}",
                        block.client, block.seconds_left, block.reason
                    )
                }
            }),
    )
}

async fn unblock_traffic_control_client(
    State(state): State<Arc<AuthorityState>>,
    Query(query): Query<UnblockQuery>,
) -> (StatusCode, String) {
    unblock_traffic_control_client_response(&state, query)
}

fn unblock_traffic_control_client_response(
    state: &AuthorityState,
    UnblockQuery { client }: UnblockQuery,
) -> (StatusCode, String) {
    change_response(
        state
            .unblock_traffic_control_client(&client)
            .and_then(|change| {
                let client = state.traffic_control_blocklist_name_of_client(&client)?;
                info!(client =% client, "Traffic control client unblocked");
                let message = match change.outcome {
                    true => format!("Unblocked {client}."),
                    false => format!(
                        "{client} had no block in force; what the spam and error policies \
                         counted for it and its simulation gas balance were reset."
                    ),
                };
                Ok(with_notes(message, change.notes))
            }),
    )
}

async fn traffic_control_simulation_gas_balances(
    State(state): State<Arc<AuthorityState>>,
    Query(query): Query<SimulationGasBalancesQuery>,
) -> Response {
    traffic_control_simulation_gas_balances_response(&state, query)
}

fn traffic_control_simulation_gas_balances_response(
    state: &AuthorityState,
    SimulationGasBalancesQuery { top }: SimulationGasBalancesQuery,
) -> Response {
    const DEFAULT_TOP: usize = 200;
    json_response(state.traffic_control_simulation_gas_balances(top.unwrap_or(DEFAULT_TOP)))
}

async fn get_metrics_filter(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    let filter = state.node.registry_service().filter();
    (
        StatusCode::OK,
        format!(
            "metrics exposure filter:\n\
             current: {}\n\n\n\
             (startup: {})\n",
            filter.filter_string(),
            filter.startup_filter_string(),
        ),
    )
}

#[derive(Deserialize)]
struct MetricsFilterUpdate {
    filter: String,
}

async fn set_metrics_filter(
    State(state): State<Arc<AppState>>,
    Query(MetricsFilterUpdate { filter }): Query<MetricsFilterUpdate>,
) -> (StatusCode, String) {
    let new_filter = filter.trim();
    match state.node.registry_service().set_runtime_filter(new_filter) {
        Ok(()) => {
            info!(filter =% new_filter, "Metrics filter updated");
            (
                StatusCode::OK,
                format!("metrics filter set to {new_filter:?}\n"),
            )
        }
        Err(err) => (StatusCode::BAD_REQUEST, format!("{err}\n")),
    }
}

async fn reset_metrics_filter(State(state): State<Arc<AppState>>) -> (StatusCode, String) {
    state.node.registry_service().reset_runtime_filter();
    info!("Metrics filter reset to startup configuration");
    (
        StatusCode::OK,
        "metrics filter reset to startup configuration\n".into(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{body::to_bytes, extract::Query, http::Uri};
    use iota_core::authority::test_authority_builder::TestAuthorityBuilder;
    use iota_types::traffic_control::{
        AccessRules, BlockedClients, FreqThresholdConfig, PolicyConfig, PolicyType,
        SimulationGasBalances, SimulationGasLimitConfig, SimulationGasLimitStatus,
        TrafficControlStatus,
    };
    use serde::de::DeserializeOwned;
    use tower::ServiceExt;

    use super::*;

    fn query<T: DeserializeOwned>(uri: &str) -> T {
        Query::<T>::try_from_uri(&uri.parse::<Uri>().unwrap())
            .unwrap()
            .0
    }

    async fn body(response: Response) -> (StatusCode, String) {
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn json<T: DeserializeOwned>(response: Response) -> T {
        let (status, body) = body(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn authority(policy_config: Option<PolicyConfig>) -> Arc<AuthorityState> {
        let builder = TestAuthorityBuilder::new();
        match policy_config {
            Some(policy_config) => builder.with_policy_config(policy_config),
            None => builder,
        }
        .build()
        .await
    }

    async fn fullnode_authority(policy_config: PolicyConfig) -> Arc<AuthorityState> {
        TestAuthorityBuilder::new()
            .with_policy_config(policy_config)
            .as_fullnode()
            .build()
            .await
    }

    #[test]
    fn the_traffic_control_routes_read_their_queries() {
        let change: AccessRuleChangeQuery =
            query("/traffic-control/access-rules?list=deny&client=192.0.2.0/24");
        assert_eq!(change.list, AccessRuleList::Deny);
        assert_eq!(change.client, "192.0.2.0/24");
        let block: ManualBlockQuery =
            query("/traffic-control/blocklist?client=203.0.113.9&ttl_sec=3600");
        assert_eq!(
            (block.client.as_str(), block.ttl_sec),
            ("203.0.113.9", 3600)
        );
        let unblock: UnblockQuery = query("/traffic-control/blocklist?client=203.0.113.9");
        assert_eq!(unblock.client, "203.0.113.9");
        assert_eq!(
            query::<BlocklistQuery>("/traffic-control/blocklist").limit,
            None
        );
        assert_eq!(
            query::<SimulationGasBalancesQuery>("/traffic-control/simulation-gas-balances?top=5")
                .top,
            Some(5)
        );
        let params: TrafficControlReconfigParams =
            query("/traffic-control?default_action=deny&simulation_burst_gas=20");
        assert_eq!(params.default_action, Some(DefaultAction::Deny));
        assert_eq!(params.simulation_burst_gas, Some(20));
        let params: TrafficControlReconfigParams = query(
            "/traffic-control?response_items_threshold=7&response_items_enabled=false\
             &rendered_fields_threshold=8&rendered_fields_enabled=true",
        );
        assert_eq!(
            (
                params.response_items_threshold,
                params.response_items_enabled,
                params.rendered_fields_threshold,
                params.rendered_fields_enabled,
            ),
            (Some(7), Some(false), Some(8), Some(true))
        );
    }

    /// Sends a `method` request for `uri` through the traffic control routes
    /// of `state`, and returns the status and the body of the answer.
    async fn send_to_traffic_control_router(
        state: &Arc<AuthorityState>,
        method: &str,
        uri: &str,
    ) -> (StatusCode, String) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = traffic_control_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        body(response).await
    }

    #[tokio::test]
    async fn the_admin_router_serves_the_traffic_control_routes() {
        let state = authority(Some(PolicyConfig {
            dry_run: false,
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            }),
            ..Default::default()
        }))
        .await;
        let send = |method, uri| send_to_traffic_control_router(&state, method, uri);
        let ok = |(status, body): (StatusCode, String)| {
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        };

        let body = ok(send("POST", "/traffic-control?default_action=deny").await);
        assert!(body.contains("Default action: Some(Deny)"), "{body}");
        let status: TrafficControlStatus =
            serde_json::from_str(&ok(send("GET", "/traffic-control").await)).unwrap();
        assert_eq!(status.default_action, DefaultAction::Deny);
        ok(send("POST", "/traffic-control?default_action=limit").await);
        let config: PolicyConfig =
            serde_json::from_str(&ok(send("GET", "/traffic-control/config").await)).unwrap();
        assert_eq!(config.access_rules.default, DefaultAction::Limit);

        let rule = "/traffic-control/access-rules?list=deny&client=192.0.2.0/24";
        let body = ok(send("POST", rule).await);
        assert!(
            body.starts_with("Added 192.0.2.0/24 to the deny rules."),
            "{body}"
        );
        let rules: AccessRules =
            serde_json::from_str(&ok(send("GET", "/traffic-control/access-rules").await)).unwrap();
        assert_eq!(rules.deny, ["192.0.2.0/24"]);
        let body = ok(send("DELETE", rule).await);
        assert!(
            body.starts_with("Removed 192.0.2.0/24 from the deny rules."),
            "{body}"
        );
        let rules: AccessRules =
            serde_json::from_str(&ok(send("GET", "/traffic-control/access-rules").await)).unwrap();
        assert_eq!(rules.deny, Vec::<String>::new());
        let body = ok(send("DELETE", rule).await);
        assert!(
            body.starts_with("The deny rules do not hold 192.0.2.0/24."),
            "{body}"
        );

        let body = ok(send(
            "POST",
            "/traffic-control/blocklist?client=203.0.113.9&ttl_sec=60",
        )
        .await);
        assert!(body.starts_with("Blocked 203.0.113.9 for "), "{body}");
        let blocklist: BlockedClients =
            serde_json::from_str(&ok(send("GET", "/traffic-control/blocklist?limit=10").await))
                .unwrap();
        assert_eq!(blocklist.clients.len(), 1, "{blocklist:?}");
        let body = ok(send("DELETE", "/traffic-control/blocklist?client=203.0.113.9").await);
        assert!(body.starts_with("Unblocked 203.0.113.9."), "{body}");

        let controller = state.traffic_controller.clone().unwrap();
        for (client, charged) in [("198.51.100.1", 30), ("198.51.100.2", 60)] {
            let client = Some(client.parse().unwrap());
            controller
                .check(&client, &None)
                .expect("the node serves the client")
                .reserve_simulation_gas()
                .unwrap()
                .expect("the gas limit is on")
                .settle(charged, 1);
        }
        let balances: SimulationGasBalances = serde_json::from_str(&ok(send(
            "GET",
            "/traffic-control/simulation-gas-balances?top=1",
        )
        .await))
        .unwrap();
        assert_eq!(balances.balances.len(), 1, "{balances:?}");
        assert_eq!(balances.balances[0].client, "198.51.100.2");
        assert_eq!(balances.omitted, 1);
        let blocklist: BlockedClients =
            serde_json::from_str(&ok(send("GET", "/traffic-control/blocklist").await)).unwrap();
        assert_eq!(blocklist, BlockedClients::default());
        let body = ok(send("DELETE", "/traffic-control/blocklist?client=203.0.113.9").await);
        assert!(
            body.starts_with("203.0.113.9 had no block in force"),
            "{body}"
        );
    }

    /// The admin router of a fullnode changes the response-item and the
    /// rendered-field limits, and answers with the settings in force. A
    /// refused change answers 400 and applies nothing.
    #[tokio::test]
    async fn the_admin_router_changes_the_response_item_and_rendered_field_limits() {
        let state = fullnode_authority(PolicyConfig {
            spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: 100,
                ..Default::default()
            }),
            dry_run: false,
            ..Default::default()
        })
        .await;
        assert!(!state.config.is_validator());
        let (status, body) = send_to_traffic_control_router(
            &state,
            "POST",
            "/traffic-control?response_items_threshold=2000&rendered_fields_threshold=1000\
             &rendered_fields_enabled=false",
        )
        .await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::OK,
                "Traffic control configured with:\n\
                 Error threshold: None\n\
                 Spam threshold: Some(100)\n\
                 Dry run: Some(false)\n\
                 Connection blocklist TTL sec: Some(60)\n\
                 Proxy blocklist TTL sec: Some(60)\n\
                 Simulation gas per sec: None\n\
                 Simulation burst gas: None\n\
                 Default action: Some(Limit)\n\
                 Response items threshold: Some(2000)\n\
                 Response items enabled: Some(true)\n\
                 Rendered fields threshold: Some(1000)\n\
                 Rendered fields enabled: Some(false)\n\
                 The change lasts until the node restarts.\n"
            )
        );

        let (status, body) = send_to_traffic_control_router(
            &state,
            "POST",
            "/traffic-control?rendered_fields_enabled=true&response_items_threshold=1000000001",
        )
        .await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::BAD_REQUEST,
                "Invalid admin request: Threshold 1000000001 exceeds the maximum of 1000000000\n"
            )
        );
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let status: TrafficControlStatus = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (
                status.response_items_threshold,
                status.response_items_enabled,
                status.rendered_fields_threshold,
                status.rendered_fields_enabled,
            ),
            (Some(2000), Some(true), Some(1000), Some(false))
        );
        // A limit that is off has no threshold in the config.
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control/config").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let config: PolicyConfig = serde_json::from_str(&body).unwrap();
        let PolicyType::FreqThreshold(spam) = config.spam_policy_type else {
            panic!("the spam policy rate limits: {body}");
        };
        assert_eq!(
            (
                spam.response_items_threshold,
                spam.rendered_fields_threshold
            ),
            (Some(2000), None)
        );
    }

    /// An access rule with host bits set answers 400 with both readings, to
    /// add and to remove, and changes no rule.
    #[tokio::test]
    async fn the_admin_router_rejects_an_access_rule_with_host_bits() {
        let state = authority(Some(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["198.51.100.0/24".to_string()],
                ..Default::default()
            },
            ..Default::default()
        }))
        .await;
        for method in ["POST", "DELETE"] {
            let (status, body) = send_to_traffic_control_router(
                &state,
                method,
                "/traffic-control/access-rules?list=allow&client=198.51.100.7/24",
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method}: {body}");
            assert_eq!(
                body,
                "Invalid admin request: \"198.51.100.7/24\": 198.51.100.7/24 has host bits set: \
                 write 198.51.100.0/24 for the network, or 198.51.100.7 for the address\n",
                "{method}"
            );
        }
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control/access-rules").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rules: AccessRules = serde_json::from_str(&body).unwrap();
        assert_eq!(rules.allow, ["198.51.100.0/24"]);
    }

    /// An access rule for a network that the other list holds answers 400,
    /// however the request writes it, with the list to remove the network
    /// from first, and changes no rule.
    #[tokio::test]
    async fn the_admin_router_rejects_a_network_that_the_other_access_rule_list_holds() {
        let state = authority(Some(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["198.51.100.0/24".to_string()],
                deny: vec!["192.0.2.7".to_string()],
                ..Default::default()
            },
            ..Default::default()
        }))
        .await;
        for (uri, answer) in [
            (
                "/traffic-control/access-rules?list=deny&client=::ffff:198.51.100.0/120",
                "Invalid admin request: \"::ffff:198.51.100.0/120\": Cannot add 198.51.100.0/24 to \
                 the deny rules: the allow rules hold it. Remove it from the allow rules first.\n",
            ),
            (
                "/traffic-control/access-rules?list=allow&client=::ffff:192.0.2.7",
                "Invalid admin request: \"::ffff:192.0.2.7\": Cannot add 192.0.2.7/32 to the allow \
                 rules: the deny rules hold it. Remove it from the deny rules first.\n",
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, "POST", uri).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::BAD_REQUEST, answer),
                "{uri}"
            );
        }
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control/access-rules").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rules: AccessRules = serde_json::from_str(&body).unwrap();
        assert_eq!(rules.allow, ["198.51.100.0/24"]);
        assert_eq!(rules.deny, ["192.0.2.7/32"]);

        // A network inside a network of the other list is another network.
        let (status, body) = send_to_traffic_control_router(
            &state,
            "POST",
            "/traffic-control/access-rules?list=deny&client=198.51.100.7",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// The answers to the changes of the access rules and the blocklist note
    /// what the change leaves in force that the operator may not expect.
    #[tokio::test]
    async fn the_admin_router_notes_what_a_change_leaves_in_force() {
        let state = authority(Some(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["10.0.0.1".to_string(), "10.0.0.2".to_string()],
                deny: vec!["192.0.2.0/24".to_string()],
                default: DefaultAction::Deny,
                forwarders: vec![],
            },
            ..Default::default()
        }))
        .await;
        for (method, uri, answer) in [
            (
                "POST",
                "/traffic-control/access-rules?list=deny&client=10.0.0.0/8",
                "Added 10.0.0.0/8 to the deny rules.\nThe allow rules 10.0.0.1/32 and \
                 10.0.0.2/32 inside 10.0.0.0/8 still serve their addresses.\n",
            ),
            (
                "POST",
                "/traffic-control/access-rules?list=allow&client=2001:db8::1",
                "Added 2001:db8::1/128 to the allow rules.\nThe policies count each IPv6 /64 \
                 prefix as one client. A block of 2001:db8::/64 logs a block line for the whole \
                 prefix, so a firewall that acts on the line also cuts off the addresses of this \
                 rule. The node itself still serves them.\n",
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=192.0.2.7",
                "192.0.2.7 had no block in force; what the spam and error policies counted for \
                 it and its simulation gas balance were reset.\nThe deny rule 192.0.2.0/24 still \
                 refuses 192.0.2.7 outside dry run.\n",
            ),
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=2001:db8::1",
                "Removed 2001:db8::1/128 from the allow rules.\n",
            ),
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=10.0.0.1",
                "Removed 10.0.0.1/32 from the allow rules.\n",
            ),
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=10.0.0.2",
                "Removed 10.0.0.2/32 from the allow rules.\nNo allow rule is left, and the default \
                 action is deny. Outside dry run, the node refuses every client.\n",
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, method, uri).await;
            assert_eq!(
                (status, body.as_str()),
                (
                    StatusCode::OK,
                    format!("{answer}The change lasts until the node restarts.\n").as_str()
                ),
                "{method} {uri}"
            );
        }
    }

    /// The node refuses a manual block only where an allow rule decides for
    /// the address or the IPv6 prefix as written. An allow rule for one
    /// address of a prefix does not refuse a block of the prefix, nor of
    /// another address in it.
    #[tokio::test]
    async fn the_admin_router_refuses_a_manual_block_only_where_an_allow_rule_decides_for_it() {
        let state = authority(Some(PolicyConfig {
            access_rules: AccessRules {
                allow: vec!["2001:db8:1:2::7".to_string(), "2001:db8:2::/48".to_string()],
                ..Default::default()
            },
            dry_run: false,
            ..Default::default()
        }))
        .await;
        for (uri, answer) in [
            (
                "/traffic-control/blocklist?client=2001:db8:1:2::5&ttl_sec=60",
                (
                    StatusCode::OK,
                    "Blocked 2001:db8:1:2::/64 for 60 seconds.\nThe change lasts until the node \
                     restarts.\n",
                ),
            ),
            (
                "/traffic-control/blocklist?client=2001:db8:1:2::7&ttl_sec=60",
                (
                    StatusCode::BAD_REQUEST,
                    "Invalid admin request: The allow rule 2001:db8:1:2::7/128 serves \
                     2001:db8:1:2::7; remove the rule first\n",
                ),
            ),
            (
                "/traffic-control/blocklist?client=2001:db8:2:2::/64&ttl_sec=60",
                (
                    StatusCode::BAD_REQUEST,
                    "Invalid admin request: The allow rule 2001:db8:2::/48 serves \
                     2001:db8:2:2::/64; remove the rule first\n",
                ),
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, "POST", uri).await;
            assert_eq!((status, body.as_str()), answer, "{uri}");
        }
    }

    /// The answers to a block and an unblock name the client as the blocklist
    /// names it: the IPv6 prefix of an address, and the IPv4 address of an
    /// IPv4-mapped address. An unblock of another address of a blocked prefix
    /// lifts the block of the prefix.
    #[tokio::test]
    async fn the_admin_router_names_the_client_as_the_blocklist_does_in_block_and_unblock_answers()
    {
        let state = authority(Some(PolicyConfig {
            dry_run: false,
            ..Default::default()
        }))
        .await;
        for (method, uri, answer) in [
            (
                "POST",
                "/traffic-control/blocklist?client=2001:db8:1:2::5&ttl_sec=60",
                "Blocked 2001:db8:1:2::/64 for 60 seconds.",
            ),
            (
                "POST",
                "/traffic-control/blocklist?client=2001:db8:1:2::9&ttl_sec=30",
                "2001:db8:1:2::/64 keeps the longer block in force: 60 seconds left, with the \
                 reason manual.",
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=2001:db8:1:2::9",
                "Unblocked 2001:db8:1:2::/64.",
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=2001:db8:1:2::5",
                "2001:db8:1:2::/64 had no block in force; what the spam and error policies \
                 counted for it and its simulation gas balance were reset.",
            ),
            (
                "POST",
                "/traffic-control/blocklist?client=::ffff:203.0.113.9&ttl_sec=60",
                "Blocked 203.0.113.9 for 60 seconds.",
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=::ffff:203.0.113.9",
                "Unblocked 203.0.113.9.",
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=::ffff:203.0.113.9",
                "203.0.113.9 had no block in force; what the spam and error policies counted \
                 for it and its simulation gas balance were reset.",
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, method, uri).await;
            assert_eq!(
                (status, body.as_str()),
                (
                    StatusCode::OK,
                    format!("{answer}\nThe change lasts until the node restarts.\n").as_str()
                ),
                "{method} {uri}"
            );
        }
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control/blocklist").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let blocklist: BlockedClients = serde_json::from_str(&body).unwrap();
        assert_eq!(blocklist, BlockedClients::default());
    }

    /// A validator serves no simulations, so it refuses each simulation gas
    /// setting with 400 and changes nothing.
    #[tokio::test]
    async fn the_admin_router_refuses_the_simulation_gas_settings_on_a_validator() {
        let state = authority(Some(PolicyConfig::default())).await;
        assert!(state.config.is_validator());
        let computation_limit = state
            .load_epoch_store_one_call_per_task()
            .protocol_config()
            .max_gas_computation_bucket();
        for uri in [
            "/traffic-control?simulation_gas_per_sec=1".to_string(),
            format!("/traffic-control?simulation_burst_gas={computation_limit}"),
            format!(
                "/traffic-control?simulation_gas_per_sec=1&simulation_burst_gas={computation_limit}"
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, "POST", &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert!(
                body.contains("validators serve no simulations"),
                "{uri}: {body}"
            );
        }
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let status: TrafficControlStatus = serde_json::from_str(&body).unwrap();
        assert_eq!(status.simulation_gas_limit, None);
    }

    /// A validator serves none of the reads that the response-item and the
    /// rendered-field limits count, so it refuses a threshold of either limit,
    /// and turning either limit on, with 400, and changes nothing. Turning a
    /// limit off is accepted.
    #[tokio::test]
    async fn the_admin_router_refuses_the_response_item_and_rendered_field_limits_on_a_validator() {
        let state = authority(Some(PolicyConfig {
            spam_policy_type: PolicyType::FreqThreshold(FreqThresholdConfig {
                client_threshold: 100,
                ..Default::default()
            }),
            dry_run: false,
            ..Default::default()
        }))
        .await;
        assert!(state.config.is_validator());
        for uri in [
            "/traffic-control?response_items_threshold=1000",
            "/traffic-control?rendered_fields_threshold=1000",
            "/traffic-control?response_items_enabled=true",
            "/traffic-control?rendered_fields_enabled=true",
            "/traffic-control?spam_threshold=200&response_items_threshold=1000",
        ] {
            let (status, body) = send_to_traffic_control_router(&state, "POST", uri).await;
            assert_eq!(
                (status, body.as_str()),
                (
                    StatusCode::BAD_REQUEST,
                    "Invalid admin request: `response_items_threshold` or \
                     `rendered_fields_threshold` is set, or `response_items_enabled` or \
                     `rendered_fields_enabled` is true, but validators serve none of the reads \
                     that these limits count; set the limits on a fullnode\n"
                ),
                "{uri}"
            );
        }
        let (status, body) = send_to_traffic_control_router(
            &state,
            "POST",
            "/traffic-control?response_items_enabled=false&rendered_fields_enabled=false",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // A validator has no response limits, so it gives no on or off state.
        for line in [
            "Response items enabled: None\n",
            "Rendered fields enabled: None\n",
        ] {
            assert!(body.contains(line), "{body}");
        }

        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let status: TrafficControlStatus = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (
                status.spam_threshold,
                status.response_items_threshold,
                status.response_items_enabled,
                status.rendered_fields_threshold,
                status.rendered_fields_enabled,
            ),
            (Some(100), None, None, None, None)
        );
    }

    /// The node raises a configured `burst-gas` below the computation limit of
    /// one transaction to that limit. The status shows the raised value, and
    /// the config shows the configured one, so that saving the config keeps
    /// what the operator chose.
    #[tokio::test]
    async fn the_status_shows_the_burst_gas_in_force_and_the_config_the_configured_one() {
        let configured = SimulationGasLimitConfig {
            gas_per_sec: 1,
            burst_gas: 100,
        };
        let state = authority(Some(PolicyConfig {
            simulation_gas_limit: Some(configured.clone()),
            ..Default::default()
        }))
        .await;
        let computation_limit = state
            .load_epoch_store_one_call_per_task()
            .protocol_config()
            .max_gas_computation_bucket();
        assert!(
            computation_limit > configured.burst_gas,
            "the node raises burst-gas only below the limit, {computation_limit}"
        );

        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let status: TrafficControlStatus = serde_json::from_str(&body).unwrap();
        assert_eq!(
            status.simulation_gas_limit,
            Some(SimulationGasLimitStatus {
                gas_per_sec: 1,
                burst_gas: computation_limit,
            })
        );
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control/config").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let config: PolicyConfig = serde_json::from_str(&body).unwrap();
        assert_eq!(config.simulation_gas_limit, Some(configured));
    }

    /// The keys of every object in `value`, at every level.
    fn json_keys(value: &serde_json::Value) -> Vec<String> {
        match value {
            serde_json::Value::Object(map) => map
                .iter()
                .flat_map(|(key, value)| std::iter::once(key.clone()).chain(json_keys(value)))
                .collect(),
            serde_json::Value::Array(items) => items.iter().flat_map(json_keys).collect(),
            _ => Vec::new(),
        }
    }

    /// The status names every key in snake_case, also inside
    /// `simulation_gas_limit`, unlike the kebab-case keys of `policy-config`.
    #[tokio::test]
    async fn the_status_names_every_key_in_snake_case() {
        let state = authority(Some(PolicyConfig {
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1,
                burst_gas: 100,
            }),
            ..Default::default()
        }))
        .await;
        let computation_limit = state
            .load_epoch_store_one_call_per_task()
            .protocol_config()
            .max_gas_computation_bucket();

        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
        let other_keys = json_keys(&answer)
            .into_iter()
            .filter(|key| {
                !key.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
            .collect::<Vec<_>>();
        assert_eq!(other_keys, Vec::<String>::new(), "{body}");
        assert_eq!(
            answer["simulation_gas_limit"],
            serde_json::json!({
                "gas_per_sec": 1,
                "burst_gas": computation_limit,
            }),
            "{body}"
        );
    }

    /// What a subscriber wrote, as the node writes its log in plain text
    /// without `RUST_LOG_JSON`, but without the time.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLog {
        /// The lines of this module, each with its level first.
        fn admin_lines(&self) -> Vec<String> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .filter(|line| line.contains(" iota_node::admin: "))
                .map(|line| line.trim().to_owned())
                .collect()
        }
    }

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The answers to a change of the access rules name the rule as the node
    /// holds it, as the list of the rules does.
    #[tokio::test]
    async fn the_admin_router_names_an_access_rule_as_the_node_holds_it() {
        let state = authority(Some(PolicyConfig::default())).await;
        let change = "/?list=allow&client=::ffff:198.51.100.0/120";
        for (response, expected) in [
            (
                add_traffic_control_access_rule_response(&state, query(change)),
                "Added 198.51.100.0/24 to the allow rules.",
            ),
            (
                add_traffic_control_access_rule_response(&state, query(change)),
                "The allow rules already hold 198.51.100.0/24.",
            ),
            (
                remove_traffic_control_access_rule_response(&state, query(change)),
                "Removed 198.51.100.0/24 from the allow rules.",
            ),
            (
                remove_traffic_control_access_rule_response(&state, query(change)),
                "The allow rules do not hold 198.51.100.0/24.",
            ),
        ] {
            let (status, body) = response;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body, format!("{expected}\n{UNTIL_RESTART_NOTE}"));
        }
    }

    /// A manual block of a client that a longer block of a breach refuses
    /// keeps that block in force. The answer gives the reason of that block,
    /// and when the manual block ends.
    #[tokio::test]
    async fn the_answer_to_a_manual_block_under_a_longer_block_gives_its_reason_and_end() {
        let state = authority(Some(PolicyConfig {
            spam_policy_type: iota_types::traffic_control::PolicyType::TestNConnIP(1),
            spam_sample_rate: iota_types::traffic_control::Weight::one(),
            connection_blocklist_ttl_sec: 600,
            dry_run: false,
            ..Default::default()
        }))
        .await;
        state
            .traffic_controller
            .clone()
            .unwrap()
            .check(&Some("203.0.113.9".parse().unwrap()), &None)
            .expect("the node serves the client")
            .tally(iota_types::traffic_control::Weight::one(), None);
        let (status, body) =
            block_traffic_control_client_response(&state, query("/?client=203.0.113.9&ttl_sec=60"));
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.starts_with("203.0.113.9 keeps the longer block in force: "),
            "{body}"
        );
        assert!(
            body.contains(", with the reason spam. The manual block ends in 60 seconds."),
            "{body}"
        );
    }

    /// Each change of traffic control through the admin API logs one info
    /// line with what it changed. A refused request logs no line, and neither
    /// does a request that changes nothing.
    #[tokio::test]
    async fn the_admin_router_logs_each_change_of_traffic_control() {
        let state = authority(Some(PolicyConfig {
            access_rules: AccessRules {
                deny: vec!["192.0.2.0/24".to_string()],
                ..Default::default()
            },
            dry_run: false,
            ..Default::default()
        }))
        .await;
        assert!(state.config.is_validator());
        let log = CapturedLog::default();
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_writer(log.clone())
                .finish(),
        );
        for (method, uri, status, line) in [
            (
                "POST",
                "/traffic-control?connection_blocklist_ttl_sec=300&dry_run=false",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control settings updated \
                     settings=TrafficControlReconfigParams { error_threshold: None, \
                     spam_threshold: None, dry_run: Some(false), connection_blocklist_ttl_sec: \
                     Some(300), proxy_blocklist_ttl_sec: None, simulation_gas_per_sec: None, \
                     simulation_burst_gas: None, default_action: None, response_items_threshold: \
                     None, response_items_enabled: None, rendered_fields_threshold: None, \
                     rendered_fields_enabled: None }",
                ),
            ),
            // The values in force change nothing.
            (
                "POST",
                "/traffic-control?connection_blocklist_ttl_sec=300&dry_run=false",
                StatusCode::OK,
                None,
            ),
            ("POST", "/traffic-control", StatusCode::OK, None),
            // A validator refuses the simulation gas settings.
            (
                "POST",
                "/traffic-control?simulation_gas_per_sec=1",
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "POST",
                "/traffic-control/access-rules?list=allow&client=10.0.0.1",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control access rule added list=allow \
                     network=10.0.0.1/32",
                ),
            ),
            // The allow rules hold it already.
            (
                "POST",
                "/traffic-control/access-rules?list=allow&client=10.0.0.1",
                StatusCode::OK,
                None,
            ),
            // The deny rules hold it.
            (
                "POST",
                "/traffic-control/access-rules?list=allow&client=192.0.2.0/24",
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=10.0.0.1",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control access rule removed list=allow \
                     network=10.0.0.1/32",
                ),
            ),
            // The allow rules no longer hold it.
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=10.0.0.1",
                StatusCode::OK,
                None,
            ),
            // The node holds the rule as the IPv4 network.
            (
                "POST",
                "/traffic-control/access-rules?list=allow&client=::ffff:198.51.100.0/120",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control access rule added list=allow \
                     network=198.51.100.0/24",
                ),
            ),
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=::ffff:198.51.100.0/120",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control access rule removed list=allow \
                     network=198.51.100.0/24",
                ),
            ),
            (
                "POST",
                "/traffic-control/blocklist?client=2001:db8:1:2::5&ttl_sec=60",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control client blocked \
                     client=2001:db8:1:2::/64 ttl_sec=60",
                ),
            ),
            // The longer block of the prefix stays in force, and the manual
            // block is set.
            (
                "POST",
                "/traffic-control/blocklist?client=2001:db8:1:2::9&ttl_sec=30",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control client blocked \
                     client=2001:db8:1:2::/64 ttl_sec=30",
                ),
            ),
            (
                "POST",
                "/traffic-control/blocklist?client=203.0.113.9&ttl_sec=0",
                StatusCode::BAD_REQUEST,
                None,
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=2001:db8:1:2::9",
                StatusCode::OK,
                Some(
                    "INFO iota_node::admin: Traffic control client unblocked \
                     client=2001:db8:1:2::/64",
                ),
            ),
            // An unblock also resets the counts of a client with no block.
            (
                "DELETE",
                "/traffic-control/blocklist?client=203.0.113.9",
                StatusCode::OK,
                Some("INFO iota_node::admin: Traffic control client unblocked client=203.0.113.9"),
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=no-address",
                StatusCode::BAD_REQUEST,
                None,
            ),
        ] {
            let logged = log.admin_lines().len();
            let (answer_status, body) = send_to_traffic_control_router(&state, method, uri).await;
            assert_eq!(answer_status, status, "{method} {uri}: {body}");
            assert_eq!(
                log.admin_lines()[logged..],
                Vec::from_iter(line.map(str::to_owned)),
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn the_admin_router_refuses_the_old_paths_and_the_other_methods_of_traffic_control() {
        let state = authority(Some(PolicyConfig {
            dry_run: false,
            ..Default::default()
        }))
        .await;
        for (method, uri, expected) in [
            ("GET", "/traffic-control/rules", StatusCode::NOT_FOUND),
            (
                "POST",
                "/traffic-control/rules/add?list=deny&client=192.0.2.0/24",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/traffic-control/rules/remove?list=deny&client=192.0.2.0/24",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/traffic-control/block?client=203.0.113.9&ttl_sec=60",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/traffic-control/unblock?client=203.0.113.9",
                StatusCode::NOT_FOUND,
            ),
            ("DELETE", "/traffic-control", StatusCode::METHOD_NOT_ALLOWED),
            (
                "DELETE",
                "/traffic-control/config",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                "PUT",
                "/traffic-control/access-rules?list=deny&client=192.0.2.0/24",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                "PUT",
                "/traffic-control/blocklist?client=203.0.113.9&ttl_sec=60",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                "GET",
                "/traffic-control/clients?top=10",
                StatusCode::NOT_FOUND,
            ),
            (
                "DELETE",
                "/traffic-control/simulation-gas-balances",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, method, uri).await;
            assert_eq!(status, expected, "{method} {uri}: {body}");
        }
        // None of the refused requests reached a handler.
        assert_eq!(
            state.traffic_control_access_rules().unwrap(),
            AccessRules::default()
        );
        assert_eq!(
            state.traffic_control_blocklist(10).unwrap(),
            BlockedClients::default()
        );
    }

    #[tokio::test]
    async fn the_admin_router_rejects_an_unknown_query_parameter_of_a_traffic_control_route() {
        let state = authority(Some(PolicyConfig::default())).await;
        for (method, uri, parameter) in [
            (
                "POST",
                "/traffic-control?dry_run=false&default-action=deny",
                "default-action",
            ),
            ("GET", "/traffic-control?dry_run=true", "dry_run"),
            ("GET", "/traffic-control/config?limit=5", "limit"),
            ("GET", "/traffic-control/access-rules?list=allow", "list"),
            (
                "POST",
                "/traffic-control/access-rules?list=allow&client=192.0.2.1&ttl_sec=60",
                "ttl_sec",
            ),
            (
                "DELETE",
                "/traffic-control/access-rules?list=allow&client=192.0.2.1&ttl_sec=60",
                "ttl_sec",
            ),
            ("GET", "/traffic-control/blocklist?top=5", "top"),
            (
                "POST",
                "/traffic-control/blocklist?client=192.0.2.1&ttl_sec=60&ttl=60",
                "ttl",
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=192.0.2.1&ttl_sec=60",
                "ttl_sec",
            ),
            (
                "GET",
                "/traffic-control/simulation-gas-balances?limit=5",
                "limit",
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, method, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {body}");
            assert!(
                body.contains(&format!("unknown field `{parameter}`")),
                "{method} {uri}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn every_traffic_control_route_rejects_a_request_while_traffic_control_is_off() {
        let state = authority(None).await;
        let mut responses = vec![
            traffic_control_response(&state, TrafficControlReconfigParams::default()).await,
            add_traffic_control_access_rule_response(
                &state,
                query("/?list=allow&client=192.0.2.1"),
            ),
            remove_traffic_control_access_rule_response(
                &state,
                query("/?list=allow&client=192.0.2.1"),
            ),
            block_traffic_control_client_response(&state, query("/?client=192.0.2.1&ttl_sec=9")),
            unblock_traffic_control_client_response(&state, query("/?client=192.0.2.1")),
        ];
        for response in [
            traffic_control_status_response(&state, Ok(())),
            traffic_control_config_response(&state),
            traffic_control_access_rules_response(&state),
            traffic_control_blocklist_response(&state, query("/")),
            traffic_control_simulation_gas_balances_response(&state, query("/")),
        ] {
            responses.push(body(response).await);
        }
        for (status, body) in responses {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(body.contains("not configured"), "{body}");
        }
    }

    #[tokio::test]
    async fn the_routes_change_and_report_traffic_control() {
        let state = authority(Some(PolicyConfig {
            dry_run: false,
            ..Default::default()
        }))
        .await;

        let status: TrafficControlStatus =
            json(traffic_control_status_response(&state, Ok(()))).await;
        assert_eq!(status.default_action, DefaultAction::Limit);
        let (status, body) = body(traffic_control_status_response(
            &state,
            Query::<NoQueryParameters>::try_from_uri(&"/?dry_run=true".parse().unwrap())
                .map(|_| ()),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("unknown field `dry_run`"), "{body}");
        assert!(
            body.ends_with("; use POST to change the settings\n"),
            "{body}"
        );
        let config: PolicyConfig = json(traffic_control_config_response(&state)).await;
        assert!(!config.dry_run);

        let (status, body) = traffic_control_response(&state, query("/?default_action=deny")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(DEFAULT_DENY_WARNING), "{body}");
        for advice in [
            "With `client-id-source: socket-addr`, add allow rules for them first.",
            "With `x-forwarded-for`, allow rules cannot admit them",
        ] {
            assert!(body.contains(advice), "{body}");
        }
        assert!(body.ends_with(UNTIL_RESTART_NOTE), "{body}");
        let status: TrafficControlStatus =
            json(traffic_control_status_response(&state, Ok(()))).await;
        assert_eq!(status.default_action, DefaultAction::Deny);
        let (_, body) = traffic_control_response(&state, query("/?default_action=limit")).await;
        assert!(!body.contains(DEFAULT_DENY_WARNING), "{body}");

        let (status, body) = add_traffic_control_access_rule_response(
            &state,
            query("/?list=allow&client=198.51.100.7"),
        );
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.starts_with("Added 198.51.100.7/32 to the allow rules."),
            "{body}"
        );
        assert!(body.ends_with(UNTIL_RESTART_NOTE), "{body}");
        let rules: AccessRules = json(traffic_control_access_rules_response(&state)).await;
        assert_eq!(rules.allow, ["198.51.100.7/32"]);
        let (_, body) = remove_traffic_control_access_rule_response(
            &state,
            query("/?list=allow&client=198.51.100.7"),
        );
        assert!(
            body.starts_with("Removed 198.51.100.7/32 from the allow rules."),
            "{body}"
        );

        let (status, body) = block_traffic_control_client_response(
            &state,
            query("/?client=203.0.113.9&ttl_sec=3600"),
        );
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with("Blocked 203.0.113.9 for "), "{body}");
        assert!(!body.contains("Dry run is on"), "{body}");
        let (_, body) =
            block_traffic_control_client_response(&state, query("/?client=203.0.113.9&ttl_sec=60"));
        assert!(
            body.starts_with("203.0.113.9 keeps the longer block in force: "),
            "{body}"
        );
        let blocklist: BlockedClients =
            json(traffic_control_blocklist_response(&state, query("/"))).await;
        assert_eq!(blocklist.clients.len(), 1);
        assert_eq!(blocklist.clients[0].reason, BlockReason::Manual);

        let (status, body) =
            unblock_traffic_control_client_response(&state, query("/?client=203.0.113.9"));
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with("Unblocked 203.0.113.9."), "{body}");
        let blocklist: BlockedClients = json(traffic_control_blocklist_response(
            &state,
            query("/?limit=10"),
        ))
        .await;
        assert_eq!(blocklist, BlockedClients::default());
    }

    #[tokio::test]
    async fn the_traffic_control_routes_change_what_the_node_serves() {
        let state = authority(Some(PolicyConfig {
            dry_run: false,
            ..Default::default()
        }))
        .await;
        let controller = state.traffic_controller.clone().unwrap();
        let client = "192.0.2.1".parse().unwrap();
        let served = || controller.check(&Some(client), &None).is_ok();
        assert!(served());

        add_traffic_control_access_rule_response(&state, query("/?list=deny&client=192.0.2.0/24"));
        assert!(!served());
        remove_traffic_control_access_rule_response(
            &state,
            query("/?list=deny&client=192.0.2.0/24"),
        );
        assert!(served());

        block_traffic_control_client_response(&state, query("/?client=192.0.2.1&ttl_sec=60"));
        assert!(!served());
        // An allow rule lifts the block, so the client stays served without it.
        add_traffic_control_access_rule_response(&state, query("/?list=allow&client=192.0.2.1"));
        assert!(served());
        remove_traffic_control_access_rule_response(&state, query("/?list=allow&client=192.0.2.1"));
        assert!(served());
        block_traffic_control_client_response(&state, query("/?client=192.0.2.1&ttl_sec=60"));
        assert!(!served());
        unblock_traffic_control_client_response(&state, query("/?client=192.0.2.1"));
        assert!(served());

        traffic_control_response(&state, query("/?default_action=deny")).await;
        assert!(!served());
        traffic_control_response(&state, query("/?default_action=limit")).await;
        assert!(served());
    }

    #[tokio::test]
    async fn a_manual_block_under_dry_run_says_the_node_still_serves_the_client() {
        let state = authority(Some(PolicyConfig {
            dry_run: true,
            ..Default::default()
        }))
        .await;
        let (status, body) =
            block_traffic_control_client_response(&state, query("/?client=203.0.113.9&ttl_sec=60"));
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("Dry run is on, so the node still serves it."),
            "{body}"
        );
    }

    /// A threshold for a policy that is off answers 400. The answer names the
    /// policy and the config that gives it the threshold of the request, and
    /// that config loads. The request changes nothing, also not the dry run
    /// that it sets as well.
    #[tokio::test]
    async fn a_threshold_for_a_policy_that_is_off_names_the_policy_and_its_config() {
        let state = authority(Some(PolicyConfig {
            spam_policy_type: PolicyType::NoOp,
            error_policy_type: PolicyType::NoOp,
            dry_run: false,
            ..Default::default()
        }))
        .await;
        for (parameter, policy) in [("spam_threshold", "spam"), ("error_threshold", "error")] {
            let (status, body) = send_to_traffic_control_router(
                &state,
                "POST",
                &format!("/traffic-control?dry_run=true&{parameter}=10"),
            )
            .await;
            assert_eq!(
                (status, body.as_str()),
                (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Invalid admin request: The {policy} policy is off (NoOp), so it has no \
                         threshold. To use a threshold, set `{policy}-policy-type: \
                         {{freq-threshold: {{client-threshold: 10}}}}` in the node config and \
                         restart the node\n"
                    )
                    .as_str()
                ),
                "{parameter}"
            );
            let config: PolicyConfig = serde_yaml::from_str(body.split('`').nth(1).unwrap())
                .unwrap_or_else(|err| panic!("{parameter}: the config in the answer: {err}"));
            let policy_type = match policy {
                "spam" => config.spam_policy_type,
                _ => config.error_policy_type,
            };
            let PolicyType::FreqThreshold(freq_threshold) = policy_type else {
                panic!("{parameter}: {policy_type:?}");
            };
            assert_eq!(freq_threshold.client_threshold, 10, "{parameter}");
        }
        let status = state.traffic_control_status().unwrap();
        assert_eq!(
            (
                status.spam_threshold,
                status.error_threshold,
                status.dry_run
            ),
            (None, None, false)
        );
    }

    /// A manual block or an unblock of a network answers 400, with what a
    /// manual block takes and how to refuse a network. Other text that is no
    /// client answers as before. No request changes the blocklist.
    #[tokio::test]
    async fn a_manual_block_of_a_network_says_how_to_refuse_a_network() {
        let state = authority(Some(PolicyConfig {
            dry_run: false,
            ..Default::default()
        }))
        .await;
        let network = |client: &str| {
            format!(
                "Invalid admin request: {client:?} is a network. A manual block takes one IP \
                 address, or one IPv6 prefix of 64 bits as the blocklist names it. To refuse a \
                 network, add a deny rule, or block the network in the host firewall\n"
            )
        };
        let no_client = |client: &str| {
            format!(
                "Invalid admin request: {client:?} is not an IP address, nor an IPv6 prefix as the \
                 blocklist names it\n"
            )
        };
        for (method, uri, answer) in [
            (
                "POST",
                "/traffic-control/blocklist?client=203.0.113.0/24&ttl_sec=60",
                network("203.0.113.0/24"),
            ),
            (
                "POST",
                "/traffic-control/blocklist?client=2001:db8:abcd::/48&ttl_sec=60",
                network("2001:db8:abcd::/48"),
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=203.0.113.0/24",
                network("203.0.113.0/24"),
            ),
            (
                "POST",
                "/traffic-control/blocklist?client=not-an-address&ttl_sec=60",
                no_client("not-an-address"),
            ),
            (
                "DELETE",
                "/traffic-control/blocklist?client=203.0.113.0/to",
                no_client("203.0.113.0/to"),
            ),
        ] {
            let (status, body) = send_to_traffic_control_router(&state, method, uri).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::BAD_REQUEST, answer.as_str()),
                "{method} {uri}"
            );
        }
        let (status, body) =
            send_to_traffic_control_router(&state, "GET", "/traffic-control/blocklist").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let blocklist: BlockedClients = serde_json::from_str(&body).unwrap();
        assert_eq!(blocklist, BlockedClients::default());
    }

    #[tokio::test]
    async fn a_rejected_change_answers_bad_request() {
        let state = authority(Some(PolicyConfig::default())).await;
        let (status, body) =
            block_traffic_control_client_response(&state, query("/?client=203.0.113.9&ttl_sec=0"));
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, _) = error_response(IotaError::Unknown("failed".to_string()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
