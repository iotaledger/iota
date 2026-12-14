// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The line the node logs when it starts to refuse a client, and the line it
//! logs when an operator unblocks one. Host firewall tools such as fail2ban
//! and CrowdSec match on these lines, so their format is
//! part of the node's interface to operators: change it only together with
//! the filters and operator docs that match on it, and mention the change in
//! the release notes.

use std::net::IpAddr;

use iota_types::traffic_control::BlockReason;
use ipnet::IpNet;
use tracing::{info, warn};

use crate::client_access::{blocklist_key_network, forwarder_network_label, ipv6_prefix_len_of};

/// Tracing target of the block log line.
pub(crate) const BLOCK_LOG_TARGET: &str = "iota_node::client_blocked";

/// Logs that the node refuses `client` for the next `ttl_secs` seconds.
/// `client` is the blocklist key that `client_prefix` gives with
/// `ipv6_prefix_len`, and the line names a cut IPv6 key with its prefix
/// length, as in `2001:db8:1:2::/64`. Call
/// it once when a block takes effect, not for every refused request, and not
/// for a block that dry run keeps from taking effect.
///
/// In the plain-text log the line carries no span, so that it reads the same
/// whichever request caused the block. The JSON log may still add the span of
/// that request after the `target` key.
pub(crate) fn log_block(client: IpAddr, ipv6_prefix_len: u8, reason: BlockReason, ttl_secs: u64) {
    info!(
        target: BLOCK_LOG_TARGET,
        parent: None,
        "{}",
        block_log_line(client, ipv6_prefix_len, reason, ttl_secs)
    );
}

/// Logs that the node no longer refuses `client`: an operator unblocked it
/// through the admin API, or a change of the access rules lifted its block.
/// `client` is a blocklist key, as for [`log_block`].
/// A firewall that acts on the block line can lift its ban on this line.
pub(crate) fn log_unblock(client: IpAddr, ipv6_prefix_len: u8) {
    info!(
        target: BLOCK_LOG_TARGET,
        parent: None,
        "{}",
        unblock_log_line(client, ipv6_prefix_len)
    );
}

/// Logs a warning that a policy blocked `client`, a blocklist key that holds
/// the listed forwarders `forwarders` or lies inside the one of them, for the
/// next `ttl_secs` seconds. The node logs no block line for such a key, so that a firewall does not
/// ban the forwarder. This line must not match a filter for the block line: it carries
/// neither the target nor the words of [`log_block`].
pub(crate) fn log_forwarder_block(
    client: IpAddr,
    ipv6_prefix_len: u8,
    forwarders: &[IpNet],
    reason: BlockReason,
    ttl_secs: u64,
) {
    warn!(
        parent: None,
        "{}",
        forwarder_block_warning(client, ipv6_prefix_len, forwarders, reason, ttl_secs)
    );
}

/// The blocklist key `client` as the log lines and the admin API name it: an
/// IPv4 address, an IPv6 address kept whole, or an IPv6 prefix with its
/// length, as in `2001:db8:1:2::/64`. An IPv4 client that reached a dual-stack
/// socket shows up as an IPv4-mapped IPv6 address, and is named by its IPv4
/// address, which is the one a host firewall sees.
pub(crate) fn client_name(client: IpAddr, ipv6_prefix_len: u8) -> String {
    match client.to_canonical() {
        IpAddr::V6(prefix) => match ipv6_prefix_len_of(prefix, ipv6_prefix_len) {
            128 => prefix.to_string(),
            prefix_len => format!("{prefix}/{prefix_len}"),
        },
        client => client.to_string(),
    }
}

fn block_log_line(
    client: IpAddr,
    ipv6_prefix_len: u8,
    reason: BlockReason,
    ttl_secs: u64,
) -> String {
    let client = client_name(client, ipv6_prefix_len);
    format!("client_blocked client={client} reason={reason} ttl_secs={ttl_secs}")
}

fn forwarder_block_warning(
    client: IpAddr,
    ipv6_prefix_len: u8,
    forwarders: &[IpNet],
    reason: BlockReason,
    ttl_secs: u64,
) -> String {
    let key = client_name(client, ipv6_prefix_len);
    let key_network = blocklist_key_network(client, ipv6_prefix_len);
    let labels = forwarders
        .iter()
        .map(forwarder_network_label)
        .collect::<Vec<_>>();
    let blocked = match forwarders {
        [forwarder] if *forwarder == key_network => format!("the forwarder {}", labels[0]),
        [forwarder] if forwarder.contains(&key_network) => {
            format!("{key} (it lies inside the forwarder {})", labels[0])
        }
        [_] => format!("{key} (it holds the forwarder {})", labels[0]),
        _ => format!("{key} (it holds the forwarders {})", labels.join(", ")),
    };
    format!(
        "A policy blocked {blocked} for {ttl_secs} seconds because of {reason}. The node refuses \
         every request that takes it as the client until the block ends. It still serves the \
         users that a forwarder names outside the blocked key. It logs no block line, so that a \
         firewall does not ban the forwarder."
    )
}

fn unblock_log_line(client: IpAddr, ipv6_prefix_len: u8) -> String {
    let client = client_name(client, ipv6_prefix_len);
    format!("client_unblocked client={client}")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;
    use crate::log_capture::{CapturedLog, capture_plain};

    /// Runs `f` with a subscriber that writes JSON as the node does with
    /// `RUST_LOG_JSON`, and returns what it wrote.
    fn capture_json(f: impl FnOnce()) -> CapturedLog {
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_file(true)
            .with_line_number(true)
            .json()
            .with_writer(log.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        log
    }

    #[test]
    fn the_line_names_the_client_the_reason_and_the_ttl() {
        let v4 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        assert_eq!(
            block_log_line(v4, 64, BlockReason::Spam, 300),
            "client_blocked client=203.0.113.7 reason=spam ttl_secs=300"
        );
        let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 1));
        assert_eq!(
            block_log_line(v6, 128, BlockReason::Error, 300),
            "client_blocked client=2001:db8:1:2::1 reason=error ttl_secs=300"
        );
    }

    #[test]
    fn a_block_and_an_unblock_name_the_client() {
        let v4 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        assert_eq!(
            block_log_line(v4, 64, BlockReason::Spam, 60),
            "client_blocked client=203.0.113.7 reason=spam ttl_secs=60"
        );
        let prefix = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 0));
        assert_eq!(
            unblock_log_line(prefix, 64),
            "client_unblocked client=2001:db8:1:2::/64"
        );
    }

    #[test]
    fn an_ipv6_prefix_is_named_with_its_length() {
        let prefix = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 0));
        assert_eq!(
            block_log_line(prefix, 64, BlockReason::Spam, 300),
            "client_blocked client=2001:db8:1:2::/64 reason=spam ttl_secs=300"
        );
    }

    #[test]
    fn an_ipv6_address_kept_whole_is_named_without_a_length() {
        let link_local = IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1));
        assert_eq!(
            block_log_line(link_local, 64, BlockReason::Spam, 300),
            "client_blocked client=fe80::1 reason=spam ttl_secs=300"
        );
    }

    #[test]
    fn an_ipv4_mapped_client_is_named_by_its_ipv4_address() {
        let mapped = IpAddr::V6(Ipv4Addr::new(203, 0, 113, 7).to_ipv6_mapped());
        assert_eq!(
            block_log_line(mapped, 64, BlockReason::Spam, 60),
            "client_blocked client=203.0.113.7 reason=spam ttl_secs=60"
        );
    }

    #[test]
    fn the_plain_text_output_holds_the_line_under_its_target() {
        let client = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let log = capture_plain(|| log_block(client, 64, BlockReason::Spam, 300));

        let [line] = log.lines().try_into().unwrap();
        assert!(
            line.ends_with(
                " INFO iota_node::client_blocked: \
                 client_blocked client=203.0.113.7 reason=spam ttl_secs=300"
            ),
            "{line}"
        );
    }

    /// The filter that the operator docs give a firewall: the line text
    /// `client_blocked client=` under the target of the block line.
    fn matches_the_firewall_filter(line: &str) -> bool {
        line.contains("client_blocked client=") && line.contains(BLOCK_LOG_TARGET)
    }

    #[test]
    fn the_warning_for_a_forwarder_names_the_key_the_reason_and_the_ttl() {
        let networks = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.parse::<IpNet>().unwrap())
                .collect::<Vec<_>>()
        };
        let tail = "The node refuses every request that takes it as the client until the block \
            ends. It still serves the users that a forwarder names outside the blocked key. It \
            logs no block line, so that a firewall does not ban the forwarder.";
        let v4 = |last: u8| IpAddr::V4(Ipv4Addr::new(10, 0, 0, last));
        let prefix = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, 0));
        // The key is the forwarder.
        assert_eq!(
            forwarder_block_warning(
                v4(5),
                64,
                &networks(&["10.0.0.5/32"]),
                BlockReason::Spam,
                120
            ),
            format!(
                "A policy blocked the forwarder 10.0.0.5 for 120 seconds because of spam. {tail}"
            )
        );
        // The key holds the forwarder.
        assert_eq!(
            forwarder_block_warning(
                prefix,
                64,
                &networks(&["2001:db8:1:2::5/128"]),
                BlockReason::Error,
                60
            ),
            format!(
                "A policy blocked 2001:db8:1:2::/64 (it holds the forwarder 2001:db8:1:2::5) for \
                 60 seconds because of error. {tail}"
            )
        );
        // The key holds several forwarders.
        assert_eq!(
            forwarder_block_warning(
                prefix,
                64,
                &networks(&["2001:db8:1:2::5/128", "2001:db8:1:2::/80"]),
                BlockReason::Spam,
                60
            ),
            format!(
                "A policy blocked 2001:db8:1:2::/64 (it holds the forwarders 2001:db8:1:2::5, \
                 2001:db8:1:2::/80) for 60 seconds because of spam. {tail}"
            )
        );
        // The forwarder holds the key: an IPv4 member of a listed network.
        assert_eq!(
            forwarder_block_warning(
                v4(6),
                64,
                &networks(&["10.0.0.0/24"]),
                BlockReason::Spam,
                120
            ),
            format!(
                "A policy blocked 10.0.0.6 (it lies inside the forwarder 10.0.0.0/24) for 120 \
                 seconds because of spam. {tail}"
            )
        );
        // The forwarder holds the key: an IPv6 prefix inside a wider network.
        assert_eq!(
            forwarder_block_warning(
                prefix,
                64,
                &networks(&["2001:db8:1::/48"]),
                BlockReason::Error,
                60
            ),
            format!(
                "A policy blocked 2001:db8:1:2::/64 (it lies inside the forwarder \
                 2001:db8:1::/48) for 60 seconds because of error. {tail}"
            )
        );
        // The key is a listed network.
        assert_eq!(
            forwarder_block_warning(
                prefix,
                64,
                &networks(&["2001:db8:1:2::/64"]),
                BlockReason::Error,
                60
            ),
            format!(
                "A policy blocked the forwarder 2001:db8:1:2::/64 for 60 seconds because of \
                 error. {tail}"
            )
        );
    }

    /// A firewall that acts on the block line must not act on the warning for
    /// a forwarder, since it would ban the forwarder and all its users.
    #[test]
    fn the_warning_for_a_forwarder_does_not_match_the_filter_of_the_block_line() {
        let client = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        let block = capture_plain(|| log_block(client, 64, BlockReason::Spam, 120));
        let warning = capture_plain(|| {
            log_forwarder_block(
                client,
                64,
                &["10.0.0.5/32".parse().unwrap()],
                BlockReason::Spam,
                120,
            )
        });
        let [block_line] = block.lines().try_into().unwrap();
        let [warning_line] = warning.lines().try_into().unwrap();
        assert!(matches_the_firewall_filter(&block_line), "{block_line}");
        assert!(
            !matches_the_firewall_filter(&warning_line),
            "{warning_line}"
        );
        assert!(!warning_line.contains("client_blocked"), "{warning_line}");
        assert!(!warning_line.contains(BLOCK_LOG_TARGET), "{warning_line}");
        assert!(
            warning_line.contains(" WARN iota_traffic_controller::block_log: A policy blocked the forwarder 10.0.0.5 for 120 seconds because of spam."),
            "{warning_line}"
        );
    }

    #[test]
    fn the_line_carries_no_span_of_the_request() {
        let client = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let log = capture_plain(|| {
            tracing::info_span!("request", peer = "203.0.113.7")
                .in_scope(|| log_block(client, 64, BlockReason::Spam, 300))
        });

        let [line] = log.lines().try_into().unwrap();
        assert!(
            line.ends_with(
                " INFO iota_node::client_blocked: \
                 client_blocked client=203.0.113.7 reason=spam ttl_secs=300"
            ),
            "{line}"
        );
    }

    #[test]
    fn the_json_output_holds_the_line_as_its_message() {
        let client = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let log = capture_json(|| log_block(client, 64, BlockReason::Error, 300));

        let [line] = log.lines().try_into().unwrap();
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["level"], "INFO");
        assert_eq!(event["target"], BLOCK_LOG_TARGET);
        assert_eq!(
            event["fields"]["message"],
            "client_blocked client=203.0.113.7 reason=error ttl_secs=300"
        );
    }
}
