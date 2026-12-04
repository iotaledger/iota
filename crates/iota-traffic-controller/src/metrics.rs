// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use prometheus_filtered::{
    IntCounter, IntCounterVec, IntGauge, MetricLevel, Registry,
    register_int_counter_vec_with_registry, register_int_counter_with_registry,
    register_int_gauge_with_registry,
};

#[derive(Clone)]
pub struct TrafficControllerMetrics {
    pub tallies: IntCounter,
    pub unresolved_client_requests: IntCounter,
    pub connection_ip_blocklist_len: IntGauge,
    pub proxy_ip_blocklist_len: IntGauge,
    pub requests_blocked_at_protocol: IntCounter,
    pub rate_limiter_evictions: IntCounter,
    pub num_dry_run_blocked_requests: IntCounter,
    pub num_dry_run_deny_rule_requests: IntCounter,
    pub num_dry_run_default_deny_requests: IntCounter,
    pub allow_rule_requests: IntCounter,
    pub deny_rule_requests: IntCounter,
    pub blocklist_requests: IntCounter,
    pub default_deny_requests: IntCounter,
    pub allow_rules: IntGauge,
    pub deny_rules: IntGauge,
    pub default_deny: IntGauge,
    pub forwarded_requests: IntCounter,
    pub forwarder_requests_naming_no_user: IntCounter,
    pub client_ip_header_requests_from_non_forwarders: IntCounter,
    pub simulation_gas_charged: IntCounter,
    pub simulation_gas_refusals: IntCounter,
    pub num_dry_run_simulation_gas_refusals: IntCounter,
    pub simulation_gas_per_sec: IntGauge,
    pub simulation_burst_gas: IntGauge,
    pub tally_handled: IntCounter,
    pub error_tally_handled: IntCounter,
    pub tally_error_types: IntCounterVec,
    pub spam_client_threshold: IntGauge,
    pub error_client_threshold: IntGauge,
    pub spam_proxied_client_threshold: IntGauge,
    pub error_proxied_client_threshold: IntGauge,
    pub spam_response_items_threshold: IntGauge,
    pub spam_rendered_fields_threshold: IntGauge,
    pub dry_run_enabled: IntGauge,
    pub connection_blocklist_ttl_sec: IntGauge,
    pub proxy_blocklist_ttl_sec: IntGauge,
}

impl TrafficControllerMetrics {
    pub fn new(registry: &Registry) -> Self {
        let metrics = Self {
            tallies: register_int_counter_with_registry!("tallies", "Number of tallies", registry)
                .unwrap(),
            unresolved_client_requests: register_int_counter_with_registry!(
                "traffic_control_unresolved_client_requests",
                "Number of requests whose client IP the node could not resolve",
                registry;
                MetricLevel::Warn
            )
            .unwrap(),
            connection_ip_blocklist_len: register_int_gauge_with_registry!(
                "connection_ip_blocklist_len",
                // make the below a multiline string
                "Number of connection IP addresses (IP addresses as registered \
                    via direct socket connection to the reporting node) in the \
                    protocol layer blocklist",
                registry
            )
            .unwrap(),
            proxy_ip_blocklist_len: register_int_gauge_with_registry!(
                "proxy_ip_blocklist_len",
                // make the below a multiline string
                "Number of proxy IP addresses (IP addresses as collected \
                    via some mechanism through proxy node such as fullnode) \
                    in the protocol layer blocklist",
                registry
            )
            .unwrap(),
            requests_blocked_at_protocol: register_int_counter_with_registry!(
                "requests_blocked_at_protocol",
                "Number of requests blocked by this node at the protocol level",
                registry
            )
            .unwrap(),
            rate_limiter_evictions: register_int_counter_with_registry!(
                "rate_limiter_evictions",
                "Number of per-client rate-limiter states evicted because an LRU \
                    cache reached its capacity",
                registry
            )
            .unwrap(),
            num_dry_run_blocked_requests: register_int_counter_with_registry!(
                "traffic_control_num_dry_run_blocked_requests",
                "Number of requests from blocklisted clients that dry run mode served",
                registry
            )
            .unwrap(),
            num_dry_run_deny_rule_requests: register_int_counter_with_registry!(
                "traffic_control_num_dry_run_deny_rule_requests",
                "Number of requests that a deny rule matched and dry run mode served",
                registry
            )
            .unwrap(),
            num_dry_run_default_deny_requests: register_int_counter_with_registry!(
                "traffic_control_num_dry_run_default_deny_requests",
                "Number of requests that the default action deny would refuse and dry run \
                    mode served",
                registry
            )
            .unwrap(),
            allow_rule_requests: register_int_counter_with_registry!(
                "traffic_control_allow_rule_requests",
                "Number of requests that an allow rule matched, which no policy counts",
                registry
            )
            .unwrap(),
            deny_rule_requests: register_int_counter_with_registry!(
                "traffic_control_deny_rule_requests",
                "Number of requests that a deny rule refused",
                registry
            )
            .unwrap(),
            blocklist_requests: register_int_counter_with_registry!(
                "traffic_control_blocklist_requests",
                "Number of requests from blocklisted clients that the node refused",
                registry
            )
            .unwrap(),
            default_deny_requests: register_int_counter_with_registry!(
                "traffic_control_default_deny_requests",
                "Number of requests that the default action deny refused",
                registry
            )
            .unwrap(),
            allow_rules: register_int_gauge_with_registry!(
                "traffic_control_allow_rules",
                "Number of allow rules in force",
                registry
            )
            .unwrap(),
            deny_rules: register_int_gauge_with_registry!(
                "traffic_control_deny_rules",
                "Number of deny rules in force",
                registry
            )
            .unwrap(),
            default_deny: register_int_gauge_with_registry!(
                "traffic_control_default_deny",
                "If 1, the default action is deny; if 0, it is limit",
                registry
            )
            .unwrap(),
            forwarded_requests: register_int_counter_with_registry!(
                "traffic_control_forwarded_requests",
                "Number of requests from a forwarder that the node took as requests of the user \
                    the forwarder named",
                registry
            )
            .unwrap(),
            forwarder_requests_naming_no_user: register_int_counter_with_registry!(
                "traffic_control_forwarder_requests_naming_no_user",
                "Number of requests from a forwarder whose client IP header names no user that \
                    the node takes: the header is repeated or not one IP address, or it names a \
                    forwarder, an unspecified address, or a loopback address while the forwarder \
                    does not connect over loopback. The node takes them as the forwarder's own \
                    requests",
                registry
            )
            .unwrap(),
            client_ip_header_requests_from_non_forwarders: register_int_counter_with_registry!(
                "traffic_control_client_ip_header_requests_from_non_forwarders",
                "Number of requests with the client IP header from a client that is no \
                    forwarder, whose header the node ignores. A service that names its users, \
                    but that the node does not list as a forwarder, shows here",
                registry
            )
            .unwrap(),
            simulation_gas_charged: register_int_counter_with_registry!(
                "traffic_control_simulation_gas_charged",
                "Gas units charged to clients for simulations",
                registry;
                MetricLevel::Warn
            )
            .unwrap(),
            simulation_gas_refusals: register_int_counter_with_registry!(
                "traffic_control_simulation_gas_refusals",
                "Number of simulations refused because their client was over its gas limit",
                registry;
                MetricLevel::Warn
            )
            .unwrap(),
            num_dry_run_simulation_gas_refusals: register_int_counter_with_registry!(
                "traffic_control_num_dry_run_simulation_gas_refusals",
                "Number of simulations whose client was over its gas limit and dry run mode \
                    served",
                registry;
                MetricLevel::Warn
            )
            .unwrap(),
            simulation_gas_per_sec: register_int_gauge_with_registry!(
                "traffic_control_simulation_gas_per_sec",
                "Gas units a client's simulation balance refills by each second, 0 without a \
                    limit",
                registry
            )
            .unwrap(),
            simulation_burst_gas: register_int_gauge_with_registry!(
                "traffic_control_simulation_burst_gas",
                "The largest simulation gas balance of a client, at least the computation \
                    limit of one transaction, 0 without a limit",
                registry
            )
            .unwrap(),
            tally_handled: register_int_counter_with_registry!(
                "traffic_control_tally_handled",
                "Number of tallies handled",
                registry
            )
            .unwrap(),
            error_tally_handled: register_int_counter_with_registry!(
                "traffic_control_error_tally_handled",
                "Number of error tallies handled",
                registry
            )
            .unwrap(),
            tally_error_types: register_int_counter_vec_with_registry!(
                "traffic_control_tally_error_types",
                "Number of tally errors, grouped by error type",
                &["error_type"],
                registry
            )
            .unwrap(),
            spam_client_threshold: register_int_gauge_with_registry!(
                "spam_client_threshold",
                "Spam client threshold",
                registry
            )
            .unwrap(),
            error_client_threshold: register_int_gauge_with_registry!(
                "error_client_threshold",
                "Error client threshold",
                registry
            )
            .unwrap(),
            spam_proxied_client_threshold: register_int_gauge_with_registry!(
                "spam_proxied_client_threshold",
                "Spam proxied client threshold",
                registry
            )
            .unwrap(),
            error_proxied_client_threshold: register_int_gauge_with_registry!(
                "error_proxied_client_threshold",
                "Error proxied client threshold",
                registry
            )
            .unwrap(),
            spam_response_items_threshold: register_int_gauge_with_registry!(
                "spam_response_items_threshold",
                "Spam response-item threshold in force; -1 when the limit is off",
                registry
            )
            .unwrap(),
            spam_rendered_fields_threshold: register_int_gauge_with_registry!(
                "spam_rendered_fields_threshold",
                "Spam rendered-field threshold in force; -1 when the limit is off",
                registry
            )
            .unwrap(),
            dry_run_enabled: register_int_gauge_with_registry!(
                "dry_run_enabled",
                "If 1, dry run mode is enabled and traffic will not be blocked",
                registry
            )
            .unwrap(),
            connection_blocklist_ttl_sec: register_int_gauge_with_registry!(
                "connection_blocklist_ttl_sec",
                "Seconds a blocked direct client stays in the blocklist",
                registry
            )
            .unwrap(),
            proxy_blocklist_ttl_sec: register_int_gauge_with_registry!(
                "proxy_blocklist_ttl_sec",
                "Seconds a blocked proxied client stays in the blocklist",
                registry
            )
            .unwrap(),
        };
        // 0 is a threshold that blocks every client, and the node registers
        // these metrics also when it runs no traffic control.
        metrics.spam_response_items_threshold.set(-1);
        metrics.spam_rendered_fields_threshold.set(-1);
        metrics
    }

    pub fn new_for_tests() -> Self {
        Self::new(&Registry::new())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use iota_metrics::{MetricGroups, MetricLevel};

    use super::*;

    #[test]
    fn the_traffic_control_metric_group_covers_the_traffic_controller_metrics() {
        // The default level exposes every metric, so only the group can hide
        // one, whatever level the metric has.
        let gathered_metrics = |traffic_control| {
            let groups = MetricGroups {
                default: MetricLevel::Trace,
                traffic_control,
                ..MetricGroups::default()
            };
            let (filter, _) = groups.startup_filter(None);
            let registry = Registry::new_custom(None, None, Some(Arc::new(filter))).unwrap();
            TrafficControllerMetrics::new(&registry);
            registry.gather().len()
        };
        assert!(gathered_metrics(MetricLevel::Trace) > 0);
        assert_eq!(gathered_metrics(MetricLevel::Off), 0);
    }

    /// The node registers these metrics also when it runs no traffic control,
    /// and a threshold of 0 blocks every client.
    #[test]
    fn the_count_limit_gauges_read_off_until_a_policy_sets_them() {
        let registry = Registry::new();
        TrafficControllerMetrics::new(&registry);
        let gathered = registry.gather();
        for name in [
            "spam_response_items_threshold",
            "spam_rendered_fields_threshold",
        ] {
            let family = gathered
                .iter()
                .find(|family| family.name() == name)
                .unwrap_or_else(|| panic!("{name} is not registered"));
            assert_eq!(family.get_metric()[0].get_gauge().value(), -1.0, "{name}");
        }
    }
}
