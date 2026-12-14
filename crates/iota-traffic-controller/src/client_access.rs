// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Decides, by IP address, whether the node serves a client's request: by the
//! access rules of the node, and by the blocklist of the clients that breached
//! a policy, until their blocks expire.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv6Addr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use arc_swap::ArcSwap;
use dashmap::{DashMap, mapref::entry::Entry};
use iota_common::fatal;
use iota_metrics::spawn_monitored_task;
use iota_types::traffic_control::{
    AccessRule, AccessRuleAction, AccessRuleAdded, AccessRules, BlockReason, BlockedClient,
    BlockedClients, DEFAULT_DENY_WARNING, DefaultAction, Forwarder, ForwarderHeader, PolicyConfig,
    TrafficControlChange,
};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use parking_lot::{Mutex, ReentrantMutex};
use prometheus_filtered::IntGauge;
use tokio::time::{Interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    ClientAccess, ClientIpStatus, NoUserReason,
    block_log::{client_name, log_block, log_forwarder_block, log_unblock},
    forwarded_entries,
    metrics::TrafficControllerMetrics,
    parse_ip_or_socket_addr,
    policies::PolicyResponse,
};

const CLEAR_BLOCKLIST_INTERVAL: Duration = Duration::from_secs(3);

/// The longest blocklist TTL accepted, 30 days. It also keeps a block's
/// expiration within what `SystemTime` can hold.
pub(crate) const MAX_BLOCKLIST_TTL_SEC: u64 = 30 * 24 * 60 * 60;

/// A client the node refuses until `expiration`.
struct Block {
    expiration: SystemTime,
    reason: BlockReason,
    /// Whether the node announced this block in the log: with the block line,
    /// or, for a key that holds a listed forwarder, with the warning. Dry run
    /// blocks without logging, so that it logs nothing for clients it still
    /// serves.
    logged: bool,
    /// Whether a block of the client came from a request that it sent to
    /// this node or that a forwarder sent for it. A client that reached this
    /// node through a fullnode never connects to this node, so a host
    /// firewall cannot act on its block, and the block logs no line.
    connects_to_this_node: bool,
}

impl Block {
    /// Whether the block needs a log line: the node did not announce it, and
    /// the client connects to this node.
    fn needs_log_line(&self) -> bool {
        self.connects_to_this_node && !self.logged
    }
}

type BlockMap = Arc<DashMap<IpAddr, Block>>;

/// The blocklist TTLs in force, which the admin API can change at runtime.
struct BlocklistTtls {
    connection_blocklist_ttl_sec: AtomicU64,
    proxy_blocklist_ttl_sec: AtomicU64,
}

impl BlocklistTtls {
    fn from_config(policy_config: &PolicyConfig) -> Self {
        Self {
            connection_blocklist_ttl_sec: AtomicU64::new(
                policy_config.connection_blocklist_ttl_sec,
            ),
            proxy_blocklist_ttl_sec: AtomicU64::new(policy_config.proxy_blocklist_ttl_sec),
        }
    }

    fn connection_blocklist_ttl_sec(&self) -> u64 {
        self.connection_blocklist_ttl_sec.load(Ordering::Relaxed)
    }

    fn proxy_blocklist_ttl_sec(&self) -> u64 {
        self.proxy_blocklist_ttl_sec.load(Ordering::Relaxed)
    }
}

/// The clients that breached a policy, which the node refuses until their
/// blocks expire. It holds each client as [`client_prefix`] gives it, cut with
/// `ipv6_prefix_len`. A background task drops expired blocks until the
/// blocklist is dropped.
struct Blocklist {
    clients: BlockMap,
    /// Clients that reached this node through a fullnode.
    proxied_clients: BlockMap,
    ttls: BlocklistTtls,
    ipv6_prefix_len: u8,
    metrics: Arc<TrafficControllerMetrics>,
    shutdown: CancellationToken,
    /// Held while a block line or an unblock line is logged, together with
    /// the change or the check of the blocklist that the line reports, so
    /// that the lines come in the order of the changes. Reentrant, as code
    /// that runs on a line, such as a tracing layer, can block a client.
    log_lines: ReentrantMutex<()>,
}

impl Drop for Blocklist {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl Blocklist {
    /// Takes the TTLs and the IPv6 prefix length from `policy_config`, and
    /// spawns the task that drops expired blocks. Panics if a TTL exceeds
    /// [`MAX_BLOCKLIST_TTL_SEC`] or the prefix length is not between
    /// [`MIN_IPV6_PREFIX_LEN`] and 128.
    fn new(policy_config: &PolicyConfig, metrics: Arc<TrafficControllerMetrics>) -> Self {
        validate_blocklist_ttls(
            Some(policy_config.connection_blocklist_ttl_sec),
            Some(policy_config.proxy_blocklist_ttl_sec),
        )
        .unwrap_or_else(|err| fatal!("Invalid traffic control config: {err}"));
        let ipv6_prefix_len = policy_config.ipv6_prefix_len;
        if !(MIN_IPV6_PREFIX_LEN..=128).contains(&ipv6_prefix_len) {
            fatal!(
                "Invalid traffic control config: the IPv6 prefix length {ipv6_prefix_len} is \
                 not between {MIN_IPV6_PREFIX_LEN} and 128"
            );
        }
        if policy_config.connection_blocklist_ttl_sec == 0 {
            warn!(
                "The connection blocklist TTL is 0, thus the node refuses no client that \
                 breaches a policy"
            );
        }
        metrics
            .connection_blocklist_ttl_sec
            .set(policy_config.connection_blocklist_ttl_sec as i64);
        metrics
            .proxy_blocklist_ttl_sec
            .set(policy_config.proxy_blocklist_ttl_sec as i64);
        let clients = BlockMap::default();
        let proxied_clients = BlockMap::default();
        let shutdown = CancellationToken::new();
        let clear_loop_clients = clients.clone();
        let clear_loop_proxied_clients = proxied_clients.clone();
        let clear_loop_metrics = metrics.clone();
        let clear_loop_shutdown = shutdown.clone();
        spawn_monitored_task!(run_clear_blocklists_loop(
            clear_loop_clients,
            clear_loop_proxied_clients,
            clear_loop_metrics,
            clear_loop_shutdown
        ));
        Self {
            clients,
            proxied_clients,
            ttls: BlocklistTtls::from_config(policy_config),
            ipv6_prefix_len,
            metrics,
            shutdown,
            log_lines: ReentrantMutex::new(()),
        }
    }

    /// Whether `client` or `proxied_client` has a block in force.
    fn blocks(&self, client: &Option<IpAddr>, proxied_client: &Option<IpAddr>) -> bool {
        let prefix = |client: &Option<IpAddr>| {
            client.map(|client| client_prefix(client, self.ipv6_prefix_len))
        };
        blocked(&prefix(client), &self.clients)
            || blocked(&prefix(proxied_client), &self.proxied_clients)
    }

    /// Refuses each client that a policy reports as breaching it, except a
    /// direct client whose address `direct_client_address`, or whose whole
    /// key, an allow rule decides for, with `reason`, the reason of the
    /// policy, unless `response` gives the direct client another one. The
    /// addresses in `response` must already be cut by [`client_prefix`];
    /// `direct_client_address` is the address of the direct client before the
    /// cut.
    fn block(
        &self,
        response: PolicyResponse,
        reason: BlockReason,
        direct_client_address: Option<IpAddr>,
        rules: &ArcSwap<RuleSet>,
    ) {
        if let Some(client) = response.block_client {
            // A policy blocks only the direct client of the tally.
            let address = direct_client_address.unwrap_or(client);
            let reason = response.block_client_reason.unwrap_or(reason);
            self.block_client(client, address, reason, rules);
        }
        if let Some(client) = response.block_proxied_client {
            self.block_proxied_client(client, reason);
        }
    }

    /// Refuses `client`, the key of `address`, for the connection TTL, and
    /// logs the block line when this starts a block outside dry run. When
    /// [`Self::may_log_block_line`] does not hold, it logs the warning for a
    /// forwarder instead. No-op while the TTL is zero, and when an allow rule
    /// decides for `address` or for the whole key `client`.
    fn block_client(
        &self,
        client: IpAddr,
        address: IpAddr,
        reason: BlockReason,
        rules: &ArcSwap<RuleSet>,
    ) {
        let connects_to_this_node = true;
        let address = IpNet::from(address.to_canonical());
        if insert_block(
            &self.clients,
            &self.metrics.connection_ip_blocklist_len,
            client,
            self.ttls.connection_blocklist_ttl_sec(),
            reason,
            connects_to_this_node,
            || {
                let rules = rules.load();
                // The address at hand decides, not the other addresses of the key.
                // A rule change lifts a block of a key that an allow rule decides for as a
                // whole, so a breach must not make it again.
                let allowed = rules.allow_rule_deciding_for(&address).is_some()
                    || self.allow_rule_decides_for(&rules, client);
                (!allowed).then(|| !rules.dry_run)
            },
        ) {
            let _log_lines = self.log_lines.lock();
            // An unblock may have dropped the block since, and logged its line.
            let line = self.clients.get(&client).and_then(|block| {
                let seconds_left = seconds_left(block.expiration, SystemTime::now())?;
                Some((block.reason, seconds_left))
            });
            if let Some((line_reason, line_ttl_secs)) = line {
                self.log_block_start(&rules.load(), client, line_reason, line_ttl_secs);
            }
        }
    }

    /// Refuses `client`, which reached this node through a fullnode, for the
    /// proxy TTL. No-op while the TTL is zero. Not logged: the client never
    /// connects to this node, so a host firewall cannot act on it.
    fn block_proxied_client(&self, client: IpAddr, reason: BlockReason) {
        let connects_to_this_node = false;
        insert_block(
            &self.proxied_clients,
            &self.metrics.proxy_ip_blocklist_len,
            client,
            self.ttls.proxy_blocklist_ttl_sec(),
            reason,
            connects_to_this_node,
            || Some(false),
        );
    }

    /// Applies the TTLs that are given to the blocks applied from now on.
    fn reconfigure_ttls(
        &self,
        connection_blocklist_ttl_sec: Option<u64>,
        proxy_blocklist_ttl_sec: Option<u64>,
    ) {
        let ttls = [
            (
                connection_blocklist_ttl_sec,
                &self.ttls.connection_blocklist_ttl_sec,
                &self.metrics.connection_blocklist_ttl_sec,
            ),
            (
                proxy_blocklist_ttl_sec,
                &self.ttls.proxy_blocklist_ttl_sec,
                &self.metrics.proxy_blocklist_ttl_sec,
            ),
        ];
        for (ttl_sec, live_ttl_sec, gauge) in ttls {
            if let Some(ttl_sec) = ttl_sec {
                live_ttl_sec.store(ttl_sec, Ordering::Relaxed);
                gauge.set(ttl_sec as i64);
            }
        }
    }

    /// Drops the blocks of `client`, as a direct client and as one that
    /// reached this node through a fullnode, and returns whether it had one in
    /// force. Logs the unblock line, also when the node holds no block for
    /// `client`: a firewall ban from a block line outlives a restart of the
    /// node, and a firewall ignores the unban of an address that it does not
    /// ban.
    fn unblock(&self, client: IpAddr) -> bool {
        let _log_lines = self.log_lines.lock();
        let now = SystemTime::now();
        let mut in_force = self
            .drop_direct_block(client)
            .is_some_and(|block| now < block.expiration);
        if let Some((_, block)) = self.proxied_clients.remove(&client) {
            self.metrics.proxy_ip_blocklist_len.dec();
            in_force |= now < block.expiration;
        }
        log_unblock(client, self.ipv6_prefix_len);
        in_force
    }

    /// Drops the block of the direct client `client`, and logs the unblock
    /// line when the block was in force at `now` and its block line was
    /// logged. Call it with `log_lines` held.
    fn unblock_direct_client(&self, rules: &RuleSet, client: IpAddr, now: SystemTime) {
        if self.drop_direct_block(client).is_some_and(|block| {
            now < block.expiration && block.logged && self.may_log_block_line(rules, client)
        }) {
            log_unblock(client, self.ipv6_prefix_len);
        }
    }

    /// Drops the block of the direct client `client`, and returns it.
    fn drop_direct_block(&self, client: IpAddr) -> Option<Block> {
        let (_, block) = self.clients.remove(&client)?;
        self.metrics.connection_ip_blocklist_len.dec();
        Some(block)
    }

    /// Drops the block of each direct client that an allow rule of `rules`
    /// decides for as a whole. It leaves a block of a client that reached this
    /// node through a fullnode, and logs the unblock line only as
    /// [`Self::unblock_direct_client`] does.
    fn unblock_clients_that_an_allow_rule_decides_for(&self, rules: &RuleSet) {
        let _log_lines = self.log_lines.lock();
        let now = SystemTime::now();
        let allowed_clients = self
            .clients
            .iter()
            .map(|entry| *entry.key())
            .filter(|client| self.allow_rule_decides_for(rules, *client))
            .collect::<Vec<_>>();
        for client in allowed_clients {
            self.unblock_direct_client(rules, client, now);
        }
    }

    /// Whether an allow rule of `rules` decides for the blocklist key `client`
    /// as a whole. A block of such a key refuses no address that the rules do
    /// not decide for already.
    fn allow_rule_decides_for(&self, rules: &RuleSet, client: IpAddr) -> bool {
        rules
            .allow_rule_deciding_for(&blocklist_key_network(client, self.ipv6_prefix_len))
            .is_some()
    }

    /// Whether the node may log a block line for the blocklist key `client`
    /// under `rules`: when no listed forwarder matches an address of it.
    /// Forwarders change only with the config, so a key never gets a line
    /// while it holds a forwarder. An unblock still logs its unblock line, so
    /// that a firewall can lift a ban from before the forwarder was listed.
    fn may_log_block_line(&self, rules: &RuleSet, client: IpAddr) -> bool {
        // No block line for a forwarder, so that a firewall does not cut off all its users.
        !rules.lists_a_forwarder_in(&blocklist_key_network(client, self.ipv6_prefix_len))
    }

    /// Logs that a block of `client`, a blocklist key, started, with `ttl_secs`
    /// left: the block line, or, when the key holds a listed forwarder, the
    /// warning that tells the operator about the block. Call it with
    /// `log_lines` held.
    fn log_block_start(&self, rules: &RuleSet, client: IpAddr, reason: BlockReason, ttl_secs: u64) {
        if self.may_log_block_line(rules, client) {
            log_block(client, self.ipv6_prefix_len, reason, ttl_secs);
        } else {
            let forwarders = rules
                .forwarders_in(&blocklist_key_network(client, self.ipv6_prefix_len))
                .map(|forwarder| forwarder.network)
                .collect::<Vec<_>>();
            log_forwarder_block(client, self.ipv6_prefix_len, &forwarders, reason, ttl_secs);
        }
    }

    /// How many clients have a block in force, as a direct client, as one
    /// that reached this node through a fullnode, or as both.
    fn len_in_force(&self) -> usize {
        let now = SystemTime::now();
        let mut clients = HashSet::new();
        for blocks in [&self.clients, &self.proxied_clients] {
            clients.extend(
                blocks
                    .iter()
                    .filter(|entry| now < entry.value().expiration)
                    .map(|entry| *entry.key()),
            );
        }
        clients.len()
    }

    /// The blocks in force, direct clients first, and each kind ordered by
    /// client. At most `limit` are listed.
    fn list(&self, limit: usize) -> BlockedClients {
        let now = SystemTime::now();
        let mut blocks = Vec::new();
        for (map, proxied) in [(&self.clients, false), (&self.proxied_clients, true)] {
            let mut blocks_in_map = map
                .iter()
                .filter(|entry| now < entry.value().expiration)
                .map(|entry| (*entry.key(), entry.value().reason, entry.value().expiration))
                .collect::<Vec<_>>();
            blocks_in_map.sort_unstable_by_key(|(client, ..)| *client);
            blocks.extend(
                blocks_in_map
                    .into_iter()
                    .map(|(client, reason, expiration)| (client, proxied, reason, expiration)),
            );
        }
        let omitted = blocks.len().saturating_sub(limit);
        blocks.truncate(limit);
        let clients = blocks
            .into_iter()
            .filter_map(|(client, proxied, reason, expiration)| {
                self.describe(client, proxied, reason, expiration, now)
            })
            .collect();
        BlockedClients { clients, omitted }
    }

    /// The block of `client` as the admin API reports it, or `None` once it
    /// has expired at `now`.
    fn describe(
        &self,
        client: IpAddr,
        proxied: bool,
        reason: BlockReason,
        expiration: SystemTime,
        now: SystemTime,
    ) -> Option<BlockedClient> {
        Some(BlockedClient {
            client: client_name(client, self.ipv6_prefix_len),
            proxied,
            reason,
            seconds_left: seconds_left(expiration, now)?,
        })
    }

    /// Logs the blocks that dry run kept from being logged, now that the node
    /// refuses those clients, except those of clients that an allow rule of
    /// `rules` decides for as a whole. A block of a key that holds a listed
    /// forwarder gets its warning, as [`Self::log_block_start`] says.
    fn log_unlogged_blocks(&self, rules: &ArcSwap<RuleSet>) {
        let _log_lines = self.log_lines.lock();
        let rules = rules.load();
        let now = SystemTime::now();
        // Logged once the shard locks are released, so that requests checked
        // meanwhile do not wait on the log.
        let mut unlogged = Vec::new();
        for mut entry in self.clients.iter_mut() {
            let client = *entry.key();
            let block = entry.value_mut();
            let Ok(remaining) = block.expiration.duration_since(now) else {
                continue;
            };
            if !block.needs_log_line() || self.allow_rule_decides_for(&rules, client) {
                continue;
            }
            block.logged = true;
            unlogged.push((client, block.reason, remaining.as_secs_f64().ceil() as u64));
        }
        for (client, reason, ttl_secs) in unlogged {
            self.log_block_start(&rules, client, reason, ttl_secs);
        }
    }
}

/// One access rule in force. Its network is canonical: an IPv4 network written
/// as an IPv4-mapped IPv6 network is held as the IPv4 network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rule {
    action: AccessRuleAction,
    network: IpNet,
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.action, self.network)
    }
}

/// The name of `network`, a forwarder network or a network that an operator
/// named, in labels, log lines and notes: the address of a network that holds
/// one address, else the network.
pub(crate) fn forwarder_network_label(network: &IpNet) -> String {
    if network.prefix_len() == network.max_prefix_len() {
        network.addr().to_string()
    } else {
        network.to_string()
    }
}

/// One forwarder in force. Its network is canonical, as the network of a
/// [`Rule`] is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ForwarderEntry {
    network: IpNet,
    /// In lower case.
    header_name: http::HeaderName,
}

impl ForwarderEntry {
    /// The value of the `forwarder` label of the metrics: the address of an
    /// entry that holds one address, else its network.
    pub(crate) fn label(&self) -> String {
        forwarder_network_label(&self.network)
    }

    /// The forwarder in the shape of the config. The header is left out when
    /// it has the default values.
    pub(crate) fn to_config(&self) -> Forwarder {
        let header = ForwarderHeader {
            name: self.header_name.to_string(),
        };
        Forwarder {
            network: self.network.to_string(),
            header: (header != ForwarderHeader::default()).then_some(header),
        }
    }
}

/// The access rules and the dry-run flag in force, swapped as one unit so
/// that a check never sees half of a change, nor rules and a dry-run flag of
/// two moments. The first rule that matches a client decides. No network is in
/// the list twice, and no rule comes after a rule that holds all of its
/// addresses, so a narrower network always comes before a wider network that
/// holds it.
#[derive(Clone)]
struct RuleSet {
    rules: Vec<Rule>,
    default: DefaultAction,
    forwarders: Vec<ForwarderEntry>,
    /// The most listed forwarders that the walk passes, counting the one that
    /// connects.
    max_hops: usize,
    /// Whether the node serves the clients that a deny rule, the blocklist or
    /// the default action refuses, and only counts them.
    dry_run: bool,
}

impl RuleSet {
    /// The action of the first rule that matches `client`. `None` when no rule
    /// matches, as for a client the node could not resolve.
    fn deciding_action(&self, client: &Option<IpAddr>) -> Option<AccessRuleAction> {
        let client = client.as_ref()?.to_canonical();
        self.rules
            .iter()
            .find(|rule| rule.network.contains(&client))
            .map(|rule| rule.action)
    }

    /// The forwarder that matches `client`. The forwarders share no address,
    /// so there is at most one.
    fn forwarder_of(&self, client: IpAddr) -> Option<&ForwarderEntry> {
        let client = client.to_canonical();
        self.forwarders
            .iter()
            .find(|forwarder| forwarder.network.contains(&client))
    }

    /// The metric label of the forwarder that matches `client`. Empty when no
    /// forwarder matches.
    fn forwarder_label(&self, client: IpAddr) -> String {
        self.forwarder_of(client)
            .map_or_else(String::new, ForwarderEntry::label)
    }

    /// Whether a forwarder matches `client`.
    fn lists_as_forwarder(&self, client: IpAddr) -> bool {
        self.forwarder_of(client).is_some()
    }

    /// The forwarders that match an address of `network`.
    fn forwarders_in<'a>(
        &'a self,
        network: &'a IpNet,
    ) -> impl Iterator<Item = &'a ForwarderEntry> + 'a {
        self.forwarders.iter().filter(move |forwarder| {
            forwarder.network.contains(network) || network.contains(&forwarder.network)
        })
    }

    /// Whether a forwarder matches an address of `network`.
    fn lists_a_forwarder_in(&self, network: &IpNet) -> bool {
        self.forwarders_in(network).next().is_some()
    }

    /// The first problem that makes the list hold a rule that can never
    /// match: the same network twice, or a rule after a rule that holds all
    /// of its addresses. A rule that several rules before it hold only
    /// together is not a problem. When one rule has both problems, the same
    /// network is the one reported.
    fn check_order(&self) -> Result<(), String> {
        for (index, rule) in self.rules.iter().enumerate() {
            let before = &self.rules[..index];
            if let Some(same) = before
                .iter()
                .find(|earlier| earlier.network == rule.network)
            {
                return Err(format!(
                    "Invalid traffic control config: access-rules.rules holds {} twice: {same} \
                     and {rule}. Remove one of them",
                    rule.network
                ));
            }
            if let Some(holder) = before
                .iter()
                .find(|earlier| earlier.network.contains(&rule.network))
            {
                return Err(format!(
                    "Invalid traffic control config: the rule {rule} in access-rules.rules can \
                     never match: the rule {holder} before it holds all of its addresses. Move \
                     it before {holder} so that it decides for its addresses, or remove it"
                ));
            }
        }
        Ok(())
    }

    /// The deny rule that decides for every address of `network`, if one does:
    /// the first rule that holds the network, when it is a deny rule and no
    /// allow rule lies inside the network.
    fn deny_rule_holding_all_of(&self, network: &IpNet) -> Option<IpNet> {
        let holder = self
            .rules
            .iter()
            .find(|rule| rule.network.contains(network))?;
        let allow_inside = self
            .rules
            .iter()
            .any(|rule| rule.action == AccessRuleAction::Allow && network.contains(&rule.network));
        (holder.action == AccessRuleAction::Deny && !allow_inside).then_some(holder.network)
    }

    fn count(&self, action: AccessRuleAction) -> usize {
        self.rules
            .iter()
            .filter(|rule| rule.action == action)
            .count()
    }

    /// The allow rule that decides for `network` as a whole, if one does: the
    /// first rule that holds all of the network, when it is an allow rule.
    /// Rules inside the network do not count. For an address, this is the rule
    /// that decides for it.
    fn allow_rule_deciding_for(&self, network: &IpNet) -> Option<IpNet> {
        self.rules
            .iter()
            .find(|rule| rule.network.contains(network))
            .filter(|rule| rule.action == AccessRuleAction::Allow)
            .map(|rule| rule.network)
    }

    /// The note for rules without an allow rule under the default action
    /// `deny`, if these rules are such.
    fn no_allow_rule_left_note(&self) -> Option<String> {
        (self.count(AccessRuleAction::Allow) == 0 && self.default == DefaultAction::Deny).then(
            || {
                "No allow rule is left, and the default action is deny. Outside dry run, the node \
             refuses every client."
                    .to_string()
            },
        )
    }

    /// The note for the deny rule `deny`, if it holds allow rules, which come
    /// before it and still decide for their addresses.
    fn allow_rules_inside_note(&self, deny: IpNet) -> Option<String> {
        const MAX_LISTED_RULES: usize = 5;
        let inside = self
            .rules
            .iter()
            .filter(|rule| rule.action == AccessRuleAction::Allow && deny.contains(&rule.network))
            .map(|rule| rule.network.to_string())
            .collect::<Vec<_>>();
        match inside.as_slice() {
            [] => None,
            [rule] => Some(format!(
                "The allow rule {rule} inside {deny} still serves its addresses."
            )),
            [others @ .., last] if inside.len() <= MAX_LISTED_RULES => Some(format!(
                "The allow rules {} and {last} inside {deny} still serve their addresses.",
                others.join(", ")
            )),
            _ => Some(format!(
                "{} allow rules inside {deny} still serve their addresses.",
                inside.len()
            )),
        }
    }
}

impl RuleSet {
    /// The note for the deny rule `deny`, if it decides for a listed forwarder
    /// as a whole: the node then refuses all the requests of the forwarder,
    /// and the requests of other forwarders that name it. With `before`, the
    /// note names only the forwarders that no deny rule of `before` decided
    /// for.
    fn forwarders_stopped_note(&self, deny: IpNet, before: Option<&RuleSet>) -> Option<String> {
        const MAX_LISTED_FORWARDERS: usize = 5;
        let stopped = self
            .forwarders
            .iter()
            .filter(|forwarder| {
                self.deny_rule_holding_all_of(&forwarder.network) == Some(deny)
                    && before.is_none_or(|before| {
                        before
                            .deny_rule_holding_all_of(&forwarder.network)
                            .is_none()
                    })
            })
            .map(ForwarderEntry::label)
            .collect::<Vec<_>>();
        let which = match stopped.as_slice() {
            [] => return None,
            [forwarder] => format!("the forwarder {forwarder}"),
            [others @ .., last] if stopped.len() <= MAX_LISTED_FORWARDERS => {
                format!("the forwarders {} and {last}", others.join(", "))
            }
            _ => format!("{} forwarders", stopped.len()),
        };
        let (its, it) = if stopped.len() == 1 {
            ("its", "it")
        } else {
            ("their", "them")
        };
        Some(format!(
            "Outside dry run, the deny rule {deny} stops {which}: the node refuses all {its} \
             requests, and the requests of other forwarders that name {it}."
        ))
    }

    /// The notes for the forwarders that a deny rule of these rules decides
    /// for as a whole and that no deny rule of `before` decided for.
    fn newly_stopped_forwarders_notes(&self, before: &RuleSet) -> Vec<String> {
        let mut deny_rules: Vec<IpNet> = Vec::new();
        for forwarder in &self.forwarders {
            if before
                .deny_rule_holding_all_of(&forwarder.network)
                .is_some()
            {
                continue;
            }
            if let Some(deny) = self.deny_rule_holding_all_of(&forwarder.network) {
                if !deny_rules.contains(&deny) {
                    deny_rules.push(deny);
                }
            }
        }
        deny_rules
            .into_iter()
            .filter_map(|deny| self.forwarders_stopped_note(deny, Some(before)))
            .collect()
    }
}

/// The warning on a forwarder request that names no usable user: `what` is
/// what the node found, and `forwarder` is the client that the node takes.
fn forwarder_taken_as_client_warning(what: &str, forwarder: IpAddr) -> String {
    format!("{what}. The node takes the forwarder {forwarder} as the client")
}

/// Why the node refuses a client that no allow rule serves.
#[derive(Clone, Copy)]
enum Refusal {
    DenyRule,
    Blocklist,
    Default,
}

/// What the allow rules, the deny rules, the blocklist and the default action
/// decide for a client, before dry run.
enum Decision {
    Allowed,
    Refused(Refusal),
    Limited,
}

/// The listed forwarders that a request passed through, in the order that the
/// node followed them: the first is the connection address.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ForwarderChain(Vec<IpAddr>);

impl ForwarderChain {
    fn empty() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, forwarder: IpAddr) {
        self.0.push(forwarder);
    }

    pub(crate) fn addresses(&self) -> &[IpAddr] {
        &self.0
    }

    /// The forwarder of the last step: the one that named the client, or that
    /// the node could not read a client from. `None` for an empty chain.
    pub(crate) fn last(&self) -> Option<IpAddr> {
        self.0.last().copied()
    }
}

impl std::fmt::Debug for ForwarderChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.addresses()).finish()
    }
}

/// The client of a request, as [`ClientAccessManager::resolve_client`] takes
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RequestClient {
    /// No forwarder matches the connection: the client is the address that
    /// sent the request.
    Direct(IpAddr),
    /// The last forwarder of the chain named this user, or itself.
    NamedByForwarder {
        forwarders: ForwarderChain,
        user: IpAddr,
    },
    /// A forwarder sent the request, and the walk over the forwarders stopped
    /// at a listed forwarder. `forwarder` is that forwarder, and it is the
    /// client.
    ForwarderTakenAsClient {
        forwarders: ForwarderChain,
        forwarder: IpAddr,
    },
    /// The request carries no peer address.
    NoPeer,
}

impl RequestClient {
    pub(crate) fn ip(&self) -> Option<IpAddr> {
        match self {
            Self::Direct(ip)
            | Self::NamedByForwarder { user: ip, .. }
            | Self::ForwarderTakenAsClient { forwarder: ip, .. } => Some(*ip),
            Self::NoPeer => None,
        }
    }
}

/// The client of a request and what the node found out while it resolved
/// the client. Check the client with
/// [`TrafficController::check_resolved_client`](crate::TrafficController::check_resolved_client).
#[derive(Clone, Debug)]
pub struct ClientResolution {
    pub(crate) client: RequestClient,
    status: ClientIpStatus,
}

impl ClientResolution {
    /// What the node found out while it resolved the client. A request that
    /// [`ClientIpStatus::should_refuse_request`] refuses must not be checked.
    pub fn status(&self) -> &ClientIpStatus {
        &self.status
    }

    /// The IP address that the node resolved as the client of the request, or
    /// `None` when the request carries no peer address.
    pub fn ip(&self) -> Option<IpAddr> {
        self.client.ip()
    }
}

/// What the node found when it followed the forwarders of a request.
enum Followed {
    /// The client of the request: a user that the last forwarder names, or
    /// the last forwarder itself when it names itself and has no entry left.
    Client {
        forwarders: ForwarderChain,
        user: IpAddr,
    },
    /// The walk stopped at the listed forwarder `forwarder`, which is the
    /// client.
    ForwarderTakenAsClient {
        forwarders: ForwarderChain,
        forwarder: IpAddr,
        reason: NoUserReason,
        /// The warning for the operator, if the request has one.
        warning: Option<String>,
    },
    /// The entry that the last forwarder selects is not UTF-8: the node
    /// refuses the request.
    NotUtf8 {
        forwarders: ForwarderChain,
        header: http::HeaderName,
    },
}

/// Why the node could not select an address from the header of a forwarder.
enum NotSelected {
    /// The reason, and what the node found, as a sentence about the
    /// forwarder that wrote the entry.
    NoUser(NoUserReason, String),
    NotUtf8,
}

/// The entries of one header of a request, and how many of them the walk used.
struct ReadHeader<'a> {
    entries: Vec<&'a [u8]>,
    used: usize,
}

/// The kind of the warning for a request whose selected entry is not UTF-8.
const NOT_UTF8_KIND: &str = "not_utf8";

/// How often the node logs the same warning for one forwarder.
const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// A listed forwarder, by its network, and the kind of a warning.
type WarningKey = (IpNet, &'static str);

/// When the node last logged a warning, and how many it left out since.
type WarningState = (Instant, u64);

/// Logs a warning for a forwarder at most once for each interval and kind. A
/// line after a quiet interval says how many warnings the node left out. It
/// holds one state for each listed forwarder and kind, so a client cannot
/// grow it.
struct WarningLimiter {
    last_line: Mutex<std::collections::HashMap<WarningKey, WarningState>>,
}

impl WarningLimiter {
    fn new() -> Self {
        Self {
            last_line: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Whether to log a warning of `kind` for the forwarder `entry` at `now`,
    /// and how many warnings the node left out since its last line.
    fn admit(&self, entry: IpNet, kind: &'static str, now: Instant) -> Option<u64> {
        let mut last_line = self.last_line.lock();
        match last_line.entry((entry, kind)) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((now, 0));
                Some(0)
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let (logged_at, left_out) = slot.get_mut();
                if now.duration_since(*logged_at) >= WARNING_INTERVAL {
                    let left_out = std::mem::take(left_out);
                    *logged_at = now;
                    Some(left_out)
                } else {
                    *left_out += 1;
                    None
                }
            }
        }
    }

    /// Logs `text` as a warning for `forwarder`, if [`Self::admit`] admits it.
    fn warn(&self, rules: &RuleSet, forwarder: IpAddr, kind: &'static str, text: &str) {
        if let Some(line) = self.line_to_log(rules, forwarder, kind, text, Instant::now()) {
            warn!("{line}");
        }
    }

    /// The line that [`Self::warn`] logs at `now` for `text`, or `None` when
    /// [`Self::admit`] leaves the warning out. The state is for the listed
    /// entry that holds `forwarder`, so the members of a listed network share
    /// one warning.
    fn line_to_log(
        &self,
        rules: &RuleSet,
        forwarder: IpAddr,
        kind: &'static str,
        text: &str,
        now: Instant,
    ) -> Option<String> {
        let Some(entry) = rules.forwarder_of(forwarder) else {
            return Some(text.to_string());
        };
        match self.admit(entry.network, kind, now)? {
            0 => Some(text.to_string()),
            left_out => Some(format!(
                "{text}. The node left out {left_out} such warnings since the last such warning"
            )),
        }
    }
}

/// Decides, by IP address, whether the node serves a client's request, and
/// keeps the clients it refuses.
pub(crate) struct ClientAccessManager {
    rules: ArcSwap<RuleSet>,
    /// Held while the rules change, so that two changes do not overwrite each
    /// other.
    rules_update: Mutex<()>,
    blocklist: Blocklist,
    warnings: WarningLimiter,
    metrics: Arc<TrafficControllerMetrics>,
}

impl ClientAccessManager {
    /// Takes the access rules, the dry-run flag, the blocklist TTLs and the
    /// IPv6 prefix length from `policy_config`, and spawns the task that drops
    /// expired blocks, so it must be called from within a tokio runtime.
    ///
    /// # Panics
    ///
    /// If an access rule is neither an IP address nor a CIDR network, if it
    /// has host bits set, if `access-rules.rules` holds the same network twice
    /// or a rule after a rule that holds all of its addresses, if a forwarder is
    /// a network of prefix length 0 or has host bits set, if two forwarders
    /// share an address, if the header name of a forwarder is not a valid HTTP
    /// header name, ends in `-bin`, or is `forwarded`, if `access-rules.max-hops`
    /// is 0, if a blocklist TTL exceeds [`MAX_BLOCKLIST_TTL_SEC`], or if the
    /// IPv6 prefix length is not
    /// between [`MIN_IPV6_PREFIX_LEN`] and 128.
    pub(crate) fn new(
        policy_config: &PolicyConfig,
        metrics: Arc<TrafficControllerMetrics>,
    ) -> Self {
        metrics.dry_run_enabled.set(policy_config.dry_run as i64);
        let access_rules = &policy_config.access_rules;
        if access_rules.max_hops == 0 {
            fatal!(
                "Invalid traffic control config: access-rules.max-hops must be at least 1: it \
                 counts the forwarder that connects"
            );
        }
        let rules = RuleSet {
            rules: access_rules
                .rules
                .iter()
                .map(|rule| Rule {
                    action: rule.action,
                    network: parse_access_rule(&rule.network).unwrap_or_else(|err| {
                        fatal!(
                            "Invalid traffic control config: access rule {:?} in \
                             access-rules.rules: {err}",
                            rule.network
                        )
                    }),
                })
                .collect(),
            default: access_rules.default,
            forwarders: parse_forwarders(&access_rules.forwarders)
                .unwrap_or_else(|err| fatal!("Invalid traffic control config: {err}")),
            max_hops: access_rules.max_hops,
            dry_run: policy_config.dry_run,
        };
        if let Err(error) = rules.check_order() {
            fatal!("{error}");
        }
        warn_about_rules(&rules, policy_config);
        Self {
            rules: ArcSwap::from_pointee(rules),
            rules_update: Mutex::new(()),
            blocklist: Blocklist::new(policy_config, metrics.clone()),
            warnings: WarningLimiter::new(),
            metrics,
        }
    }

    /// Whether to serve a request from `client`, with dry run considered. The
    /// access rules match `client` only, and the first matching rule decides. When no rule matches,
    /// the blocklist and then the default action decide. A request whose client IP the node could
    /// not resolve matches no rule.
    pub(crate) fn check(
        &self,
        client: &Option<IpAddr>,
        proxied_client: &Option<IpAddr>,
    ) -> ClientAccess {
        self.check_with_rules(&self.rules.load(), client, proxied_client)
    }

    /// Decides as [`Self::check`] does, with `rules` as the rules and the
    /// dry-run flag in force.
    fn check_with_rules(
        &self,
        rules: &RuleSet,
        client: &Option<IpAddr>,
        proxied_client: &Option<IpAddr>,
    ) -> ClientAccess {
        if client.is_none() {
            self.metrics.unresolved_client_requests.inc();
        }
        let decision = self.decide(rules, client, proxied_client);
        self.apply_decision(rules, client, decision)
    }

    /// Whether to serve a request of `client` that `decision` decides under
    /// `rules`. Counts the request in the metrics, and serves a refused
    /// request when `rules` are in dry run.
    fn apply_decision(
        &self,
        rules: &RuleSet,
        client: &Option<IpAddr>,
        decision: Decision,
    ) -> ClientAccess {
        match decision {
            Decision::Allowed => {
                self.metrics.allow_rule_requests.inc();
                ClientAccess::Allowed
            }
            Decision::Refused(refusal) => self.refuse(rules, client, refusal),
            Decision::Limited => ClientAccess::Limited,
        }
    }

    /// What the access rules, the blocklist and the default action decide for
    /// `client` under `rules`, before dry run: the first matching rule, and
    /// when no rule matches, the blocklist and then the default action.
    fn decide(
        &self,
        rules: &RuleSet,
        client: &Option<IpAddr>,
        proxied_client: &Option<IpAddr>,
    ) -> Decision {
        if rules.deciding_action(client).is_none() && self.blocklist.blocks(client, proxied_client)
        {
            return Decision::Refused(Refusal::Blocklist);
        }
        match rules.deciding_action(client) {
            Some(AccessRuleAction::Allow) => Decision::Allowed,
            Some(AccessRuleAction::Deny) => Decision::Refused(Refusal::DenyRule),
            None if rules.default == DefaultAction::Deny => Decision::Refused(Refusal::Default),
            None => Decision::Limited,
        }
    }

    /// Refuses a request of `client` for `refusal`. When `rules` are in dry
    /// run it counts the refusal instead, and serves the request.
    fn refuse(&self, rules: &RuleSet, client: &Option<IpAddr>, refusal: Refusal) -> ClientAccess {
        if rules.dry_run {
            debug!("Dry run mode: Blocked request from client {:?}", client);
            match refusal {
                Refusal::DenyRule => &self.metrics.num_dry_run_deny_rule_requests,
                Refusal::Blocklist => &self.metrics.num_dry_run_blocked_requests,
                Refusal::Default => &self.metrics.num_dry_run_default_deny_requests,
            }
            .inc();
            return ClientAccess::Allowed;
        }
        debug!("Blocked request from client {:?}", client);
        self.metrics.requests_blocked_at_protocol.inc();
        match refusal {
            Refusal::DenyRule => &self.metrics.deny_rule_requests,
            Refusal::Blocklist => &self.metrics.blocklist_requests,
            Refusal::Default => &self.metrics.default_deny_requests,
        }
        .inc();
        ClientAccess::Refused
    }

    /// Adds the rule `action` `network`, and returns where it went, with
    /// notes on what the new rules leave in force. The next check applies it.
    /// The node puts the rule directly before the first rule that holds the
    /// network, or at the end when no rule holds it, so that the rules stay in
    /// a valid order. Drops the direct block of each client that an allow rule
    /// then decides for as a whole. Logs the unblock line only for a block in
    /// force whose block line was logged. Rejects a network that a rule with
    /// the other action holds as the same network, and then changes nothing.
    pub(crate) fn add_rule(
        &self,
        action: AccessRuleAction,
        network: IpNet,
    ) -> Result<TrafficControlChange<AccessRuleAdded>, String> {
        let ipv6_prefix_len = self.blocklist.ipv6_prefix_len;
        self.update_rules(|rules| {
            if let Some(same) = rules.rules.iter().find(|rule| rule.network == network) {
                return if same.action == action {
                    Ok(TrafficControlChange {
                        outcome: AccessRuleAdded::AlreadyHeld,
                        notes: Vec::new(),
                    })
                } else {
                    Err(format!(
                        "Cannot add {action} {network}: the rules hold {same}. Remove it first."
                    ))
                };
            }
            let new_rule = Rule { action, network };
            let outcome = match rules
                .rules
                .iter()
                .position(|rule| rule.network.contains(&network))
            {
                Some(place) => {
                    let holder = rules.rules[place];
                    rules.rules.insert(place, new_rule);
                    AccessRuleAdded::Before(AccessRule {
                        action: holder.action,
                        network: holder.network.to_string(),
                    })
                }
                None => {
                    rules.rules.push(new_rule);
                    AccessRuleAdded::AtEnd
                }
            };
            let notes: Vec<String> = match action {
                AccessRuleAction::Allow => {
                    long_ipv6_allow_rule_note(rules, network, ipv6_prefix_len)
                        .into_iter()
                        .collect()
                }
                AccessRuleAction::Deny => rules
                    .allow_rules_inside_note(network)
                    .into_iter()
                    .chain(rules.forwarders_stopped_note(network, None))
                    .collect(),
            };
            Ok(TrafficControlChange { outcome, notes })
        })
    }

    /// Removes the rule `action` `network`, and returns whether it was there,
    /// with notes when no allow rule is left under the default action `deny`,
    /// and when a deny rule then stops a listed forwarder.
    /// The next check applies the change. Drops the direct block of each
    /// client that an allow rule then decides for as a whole. Logs the unblock
    /// line only for a block in force whose block line was logged.
    pub(crate) fn remove_rule(
        &self,
        action: AccessRuleAction,
        network: IpNet,
    ) -> TrafficControlChange<bool> {
        self.update_rules(|rules| {
            let before = rules.clone();
            rules
                .rules
                .retain(|rule| !(rule.action == action && rule.network == network));
            let removed = rules.rules.len() != before.rules.len();
            let notes = if removed && action == AccessRuleAction::Allow {
                rules
                    .no_allow_rule_left_note()
                    .into_iter()
                    .chain(rules.newly_stopped_forwarders_notes(&before))
                    .collect()
            } else {
                Vec::new()
            };
            TrafficControlChange {
                outcome: removed,
                notes,
            }
        })
    }

    /// Applies `update` to a copy of the rules in force, puts the copy in
    /// force, and returns what `update` returns. When the allow or the deny
    /// rules changed, then drops the direct block of each client that an allow
    /// rule of the copy decides for as a whole. The default action and dry run do
    /// not change what an allow rule decides for.
    fn update_rules<T>(&self, update: impl FnOnce(&mut RuleSet) -> T) -> T {
        let _update = self.rules_update.lock();
        let old_rules = self.rules.load_full();
        let mut rules = RuleSet::clone(&old_rules);
        let outcome = update(&mut rules);
        let lists_changed = rules.rules != old_rules.rules;
        let rules = Arc::new(rules);
        self.rules.store(Arc::clone(&rules));
        if lists_changed {
            self.blocklist
                .unblock_clients_that_an_allow_rule_decides_for(&rules);
        }
        outcome
    }

    /// Drops the blocks of the client that holds `target`, the IP address or
    /// the IPv6 prefix as the blocklist names it that an operator named, and
    /// returns whether it had one in force. Notes a deny rule that still
    /// refuses the whole client, or else the address or the prefix as the
    /// operator wrote it.
    pub(crate) fn unblock(&self, target: IpNet) -> TrafficControlChange<bool> {
        let ipv6_prefix_len = self.blocklist.ipv6_prefix_len;
        let client = client_prefix(target.addr(), ipv6_prefix_len);
        let unblocked = self.blocklist.unblock(client);
        let rules = self.rules.load();
        let notes = rules
            .deny_rule_holding_all_of(&blocklist_key_network(client, ipv6_prefix_len))
            .map(|rule| (rule, client_name(client, ipv6_prefix_len)))
            .or_else(|| {
                rules
                    .deny_rule_holding_all_of(&target)
                    .map(|rule| (rule, forwarder_network_label(&target)))
            })
            .map(|(rule, name)| {
                format!("The deny rule {rule} still refuses {name} outside dry run.")
            })
            .into_iter()
            .collect();
        TrafficControlChange {
            outcome: unblocked,
            notes,
        }
    }

    /// The blocks in force, at most `limit` of them.
    pub(crate) fn blocklist(&self, limit: usize) -> BlockedClients {
        self.blocklist.list(limit)
    }

    /// How many clients have a block in force, as a direct client, as one
    /// that reached this node through a fullnode, or as both.
    pub(crate) fn blocked_len(&self) -> usize {
        self.blocklist.len_in_force()
    }

    /// The access rules in force, each in its canonical form.
    pub(crate) fn access_rules(&self) -> AccessRules {
        let rules = self.rules.load();
        AccessRules {
            rules: rules
                .rules
                .iter()
                .map(|rule| AccessRule {
                    action: rule.action,
                    network: rule.network.to_string(),
                })
                .collect(),
            default: rules.default,
            forwarders: rules
                .forwarders
                .iter()
                .map(ForwarderEntry::to_config)
                .collect(),
            max_hops: rules.max_hops,
        }
    }

    /// The client of a request that arrived from `peer` with `headers`.
    ///
    /// When no forwarder matches `peer`, the client is `peer`, and the node
    /// ignores every header. When a forwarder matches, the node follows the
    /// forwarders. The client starts as `peer`. While the client is a listed
    /// forwarder and the node took fewer than `max-hops` steps, the node takes
    /// the next value from the header of that forwarder: the last entry of the
    /// header that no earlier step used, over all its fields in order and split
    /// at the commas. The node keeps one position for each header name. The
    /// first address that is no listed forwarder is the client.
    ///
    /// When the node cannot take a value, the client is the forwarder that the
    /// walk reached: when the forwarder has no entry left in its header, when
    /// the entry is no IP address, an unspecified address, or a loopback
    /// address while that forwarder does not connect over loopback itself, and
    /// when the node took `max-hops` steps, so the client is the address that
    /// the last step reached. A forwarder that names itself is the client when
    /// it has no entry left. The node counts such a request by its reason, and
    /// logs a warning, at a limited rate, for a header that is missing or not
    /// usable. A forwarder that sends no usable header puts all its requests
    /// into the limits of one client, itself.
    pub(crate) fn resolve_client(
        &self,
        peer: Option<IpAddr>,
        headers: &http::HeaderMap,
    ) -> ClientResolution {
        self.resolve_client_with_rules(&self.rules.load(), peer, headers)
    }

    /// Resolves as [`Self::resolve_client`] does, with `rules` as the
    /// forwarders in force.
    fn resolve_client_with_rules(
        &self,
        rules: &RuleSet,
        peer: Option<IpAddr>,
        headers: &http::HeaderMap,
    ) -> ClientResolution {
        let Some(peer) = peer else {
            return ClientResolution {
                client: RequestClient::NoPeer,
                status: ClientIpStatus::SocketAddrMissing,
            };
        };
        let peer = peer.to_canonical();
        if !rules.lists_as_forwarder(peer) {
            return ClientResolution {
                client: RequestClient::Direct(peer),
                status: ClientIpStatus::Ok(peer),
            };
        }
        let (client, status) = match self.follow_forwarders(rules, peer, headers) {
            Followed::Client { forwarders, user } => (
                RequestClient::NamedByForwarder { forwarders, user },
                ClientIpStatus::Ok(user),
            ),
            Followed::ForwarderTakenAsClient {
                forwarders,
                forwarder,
                reason,
                warning,
            } => {
                let last_forwarder = forwarders.last().unwrap_or(peer);
                let label = rules.forwarder_label(last_forwarder);
                self.metrics
                    .forwarder_requests_naming_no_user
                    .with_label_values(&[&label, reason.label()])
                    .inc();
                if let Some(warning) = warning {
                    self.warnings
                        .warn(rules, last_forwarder, reason.label(), &warning);
                }
                (
                    RequestClient::ForwarderTakenAsClient {
                        forwarders,
                        forwarder,
                    },
                    ClientIpStatus::ForwarderTakenAsClient { forwarder, reason },
                )
            }
            Followed::NotUtf8 { forwarders, header } => {
                let forwarder = forwarders.last().unwrap_or(peer);
                self.warnings.warn(
                    rules,
                    forwarder,
                    NOT_UTF8_KIND,
                    &format!(
                        "The forwarder {forwarder} sent an entry in {header} that is not valid \
                         UTF-8. The node refuses the request"
                    ),
                );
                (
                    RequestClient::ForwarderTakenAsClient {
                        forwarder,
                        forwarders,
                    },
                    ClientIpStatus::ForwarderEntryNotUtf8 {
                        forwarder,
                        header: header.to_string(),
                    },
                )
            }
        };
        ClientResolution { client, status }
    }

    /// Whether to serve a request of `client`, resolved by
    /// [`Self::resolve_client`], with dry run considered. A request with no
    /// peer address is refused.
    pub(crate) fn check_resolved(&self, client: &RequestClient) -> ClientAccess {
        self.check_resolved_with_rules(&self.rules.load(), client)
    }

    /// Decides as [`Self::check_resolved`] does, with `rules` as the rules and
    /// the dry-run flag in force.
    fn check_resolved_with_rules(&self, rules: &RuleSet, client: &RequestClient) -> ClientAccess {
        match client {
            RequestClient::Direct(client) => self.check_with_rules(rules, &Some(*client), &None),
            RequestClient::NamedByForwarder { forwarders, user } => {
                self.check_forwarders_then_client(rules, forwarders, *user, true)
            }
            RequestClient::ForwarderTakenAsClient {
                forwarders,
                forwarder,
            } => self.check_forwarders_then_client(rules, forwarders, *forwarder, false),
            RequestClient::NoPeer => ClientAccess::Refused,
        }
    }

    /// Whether to serve a request that passed through `forwarders` for
    /// `client`, under `rules`, with dry run considered. A deny rule that
    /// decides for any of the forwarders refuses the request, whether or not it
    /// names a client. An allow rule that decides for a forwarder does not
    /// refuse it, and neither does a block that a policy gave the key of a
    /// forwarder, unless the forwarder is the client. Otherwise `client` is
    /// checked as [`Self::check`] checks a client: the rules, the blocklist and
    /// the default action decide. `named_by_header`
    /// is true when a header named `client`: the request is then counted as
    /// forwarded. Under dry run, a request that the forwarder check would
    /// refuse is counted once, as refused for a forwarder, and decided as
    /// [`ClientAccess::Allowed`], so that nothing charges it.
    fn check_forwarders_then_client(
        &self,
        rules: &RuleSet,
        forwarders: &ForwarderChain,
        client: IpAddr,
        named_by_header: bool,
    ) -> ClientAccess {
        let denying_forwarder = forwarders.addresses().iter().find(|forwarder| {
            rules.deciding_action(&Some(**forwarder)) == Some(AccessRuleAction::Deny)
        });
        let refusal_counted_for_forwarder = match denying_forwarder {
            Some(forwarder) => {
                if self.refuse(rules, &Some(*forwarder), Refusal::DenyRule) == ClientAccess::Refused
                {
                    return ClientAccess::Refused;
                }
                true
            }
            None => false,
        };
        if named_by_header {
            let forwarder = forwarders
                .last()
                .map_or_else(String::new, |forwarder| rules.forwarder_label(forwarder));
            self.metrics
                .forwarded_requests
                .with_label_values(&[&forwarder])
                .inc();
        }
        let client = Some(client);
        let client_decision = match self.decide(rules, &client, &None) {
            Decision::Refused(_) if refusal_counted_for_forwarder => Decision::Limited,
            decision => decision,
        };
        let access = self.apply_decision(rules, &client, client_decision);
        if refusal_counted_for_forwarder {
            return ClientAccess::Allowed;
        }
        access
    }

    /// Follows the forwarders of a request that `peer`, a listed forwarder,
    /// sent with `headers`, as [`Self::resolve_client`] describes. Returns a
    /// warning for a header that is missing or not usable, which the caller
    /// logs at a limited rate.
    fn follow_forwarders(
        &self,
        rules: &RuleSet,
        peer: IpAddr,
        headers: &http::HeaderMap,
    ) -> Followed {
        let mut forwarders = ForwarderChain::empty();
        let mut headers_read: std::collections::HashMap<http::HeaderName, ReadHeader> =
            std::collections::HashMap::new();
        let mut current = peer;
        let mut steps = 0;
        let mut named_itself = false;
        loop {
            let Some(entry) = rules.forwarder_of(current) else {
                return Followed::Client {
                    forwarders,
                    user: current,
                };
            };
            if forwarders.last() != Some(current) {
                forwarders.push(current);
            }
            let stopped_at_current =
                |forwarders, reason, what: String| Followed::ForwarderTakenAsClient {
                    forwarders,
                    forwarder: current,
                    reason,
                    warning: Some(forwarder_taken_as_client_warning(&what, current)),
                };
            if steps >= rules.max_hops {
                if named_itself {
                    return Followed::Client {
                        forwarders,
                        user: current,
                    };
                }
                let chain = forwarders
                    .addresses()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                let what = format!(
                    "The request passes through more than {} forwarders: {chain}",
                    rules.max_hops
                );
                return stopped_at_current(forwarders, NoUserReason::TooManyForwarders, what);
            }
            let name = &entry.header_name;
            let read = headers_read
                .entry(name.clone())
                .or_insert_with(|| ReadHeader {
                    entries: forwarded_entries(headers, name),
                    used: 0,
                });
            let Some(index) = read.entries.len().checked_sub(read.used + 1) else {
                if named_itself {
                    return Followed::Client {
                        forwarders,
                        user: current,
                    };
                }
                let (reason, what) = if read.entries.is_empty() {
                    (
                        NoUserReason::NoHeader,
                        format!("The forwarder {current} sent no {name} header"),
                    )
                } else {
                    (
                        NoUserReason::TooFewEntries,
                        format!(
                            "The forwarder {current} found no entry left in {name}: the \
                             forwarders before it used all of them"
                        ),
                    )
                };
                return stopped_at_current(forwarders, reason, what);
            };
            read.used += 1;
            match Self::address_of_entry(current, read.entries[index], name) {
                Ok(selected) => {
                    named_itself = selected == current;
                    current = selected;
                    steps += 1;
                }
                Err(NotSelected::NoUser(reason, what)) => {
                    return stopped_at_current(forwarders, reason, what);
                }
                Err(NotSelected::NotUtf8) => {
                    return Followed::NotUtf8 {
                        forwarders,
                        header: name.clone(),
                    };
                }
            }
        }
    }

    /// The address that the entry `entry` of the header `name` holds, which
    /// the forwarder `writer` wrote. Returns what the node found when the entry
    /// is no usable address.
    fn address_of_entry(
        writer: IpAddr,
        entry: &[u8],
        name: &http::HeaderName,
    ) -> Result<IpAddr, NotSelected> {
        let no_user = |reason: NoUserReason, what: String| {
            Err(NotSelected::NoUser(
                reason,
                format!("The forwarder {writer} {what}"),
            ))
        };
        let Ok(entry) = std::str::from_utf8(entry) else {
            return Err(NotSelected::NotUtf8);
        };
        let Some(selected) = parse_ip_or_socket_addr(entry).map(|address| address.to_canonical())
        else {
            return no_user(
                NoUserReason::NotAnAddress,
                format!("named \"{entry}\" in {name}, which is not an IP address"),
            );
        };
        if selected.is_unspecified() {
            return no_user(
                NoUserReason::NotAUser,
                format!("named {selected}, an unspecified address, as its client"),
            );
        }
        if selected.is_loopback() && !writer.is_loopback() {
            return no_user(
                NoUserReason::NotAUser,
                format!(
                    "named {selected}, a loopback address, as its client, but it does not \
                     connect over loopback itself"
                ),
            );
        }
        Ok(selected)
    }

    /// Puts `default` in force as the default action, from the next check on,
    /// and returns whether it changed.
    pub(crate) fn set_default_action(&self, default: DefaultAction) -> bool {
        self.update_rules(|rules| {
            let changed = rules.default != default;
            rules.default = default;
            changed
        })
    }

    /// Refuses each client that a policy reports as breaching it. The
    /// addresses in `response` must already be cut by [`client_prefix`].
    /// `direct_client_address` is the address of the direct client before the
    /// cut: an allow rule that decides for it, or for the whole key, keeps the
    /// client from a block.
    pub(crate) fn block(
        &self,
        response: PolicyResponse,
        reason: BlockReason,
        direct_client_address: Option<IpAddr>,
    ) {
        self.blocklist
            .block(response, reason, direct_client_address, &self.rules);
    }

    pub(crate) fn dry_run(&self) -> bool {
        self.rules.load().dry_run
    }

    /// The connection and proxy blocklist TTLs in force.
    pub(crate) fn blocklist_ttls_sec(&self) -> (u64, u64) {
        (
            self.blocklist.ttls.connection_blocklist_ttl_sec(),
            self.blocklist.ttls.proxy_blocklist_ttl_sec(),
        )
    }

    /// Rejects blocklist TTLs that [`Self::reconfigure`] must not apply: a TTL
    /// above [`MAX_BLOCKLIST_TTL_SEC`].
    pub(crate) fn validate_reconfigure(
        &self,
        connection_blocklist_ttl_sec: Option<u64>,
        proxy_blocklist_ttl_sec: Option<u64>,
    ) -> Result<(), String> {
        validate_blocklist_ttls(connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec)
    }

    /// Applies the settings that are given, and leaves the others as they are.
    /// A changed TTL applies to the blocks applied from now on, also to a block
    /// applied as dry run goes off. The TTLs must pass
    /// [`Self::validate_reconfigure`].
    pub(crate) fn reconfigure(
        &self,
        dry_run: Option<bool>,
        connection_blocklist_ttl_sec: Option<u64>,
        proxy_blocklist_ttl_sec: Option<u64>,
    ) {
        self.blocklist
            .reconfigure_ttls(connection_blocklist_ttl_sec, proxy_blocklist_ttl_sec);
        if let Some(dry_run) = dry_run {
            self.metrics.dry_run_enabled.set(dry_run as i64);
            let was_dry_run =
                self.update_rules(|rules| std::mem::replace(&mut rules.dry_run, dry_run));
            if was_dry_run && !dry_run {
                self.blocklist.log_unlogged_blocks(&self.rules);
            }
        }
    }
}

/// Parses the forwarders. The network follows [`parse_access_rule`], so it
/// refuses a network with host bits set, such as `10.0.0.5/24`, since it could
/// mean the network or the address. It refuses a network of prefix length 0,
/// since it matches every client, and every client could then name any user.
/// It refuses a header name that is not valid, or that ends in `-bin`, which
/// gRPC reads as binary. It refuses two forwarders that share an address.
pub(crate) fn parse_forwarders(forwarders: &[Forwarder]) -> Result<Vec<ForwarderEntry>, String> {
    let mut entries: Vec<ForwarderEntry> = Vec::with_capacity(forwarders.len());
    for forwarder in forwarders {
        let invalid = |err: String| {
            format!(
                "access rule {:?} in access-rules.forwarders: {err}",
                forwarder.network
            )
        };
        let network = parse_access_rule(&forwarder.network).map_err(invalid)?;
        if network.prefix_len() == 0 {
            return Err(invalid(
                "a network of prefix length 0 matches every client, so every client could name \
                 any user"
                    .to_string(),
            ));
        }
        let header = forwarder.header_or_default();
        let header_name = http::HeaderName::from_bytes(header.name.as_bytes())
            .ok()
            .filter(|name| !name.as_str().ends_with("-bin"))
            .ok_or_else(|| {
                invalid(format!(
                    "the header name {:?} is not a valid HTTP header name, or it ends in `-bin`, \
                     which gRPC reads as binary",
                    header.name
                ))
            })?;
        if header_name.as_str() == "forwarded" {
            return Err(invalid(format!(
                "the header name {:?} holds the format of RFC 7239 (`for=...`), from which the \
                 node cannot take a client",
                header.name
            )));
        }
        if let Some(same) = entries.iter().find(|earlier| {
            earlier.network.contains(&network) || network.contains(&earlier.network)
        }) {
            return Err(format!(
                "access-rules.forwarders holds {} and {network}, which share an address. List \
                 each address once",
                same.network
            ));
        }
        entries.push(ForwarderEntry {
            network,
            header_name,
        });
    }
    Ok(entries)
}

/// Parses an access rule: an IP address, or a network in CIDR notation. The
/// rule is made canonical, as [`RuleSet`] holds it. Rejects a network with
/// host bits set, such as `203.0.113.7/16`, which can mean the network or the
/// address. Rejects an IPv4 part with a leading zero, such as `010.0.0.0/8`,
/// which some tools read as octal.
pub(crate) fn parse_access_rule(rule: &str) -> Result<IpNet, String> {
    let address = rule.split('/').next().unwrap_or(rule);
    let ipv4_text = address.rsplit(':').next().unwrap_or(address);
    if ipv4_text
        .split('.')
        .any(|part| part.len() > 1 && part.starts_with('0'))
    {
        return Err(format!(
            "{rule} has a leading zero in an IPv4 part, which some tools read as octal: write \
             the part with no leading zero"
        ));
    }
    let network = if rule.contains('/') {
        rule.parse::<IpNet>()
            .map_err(|_| "not a CIDR network: the address or the prefix length is not valid")?
    } else {
        IpNet::from(
            rule.parse::<IpAddr>()
                .map_err(|_| "not an IP address or a CIDR network".to_string())?,
        )
    };
    let network = match network {
        IpNet::V6(network) => network
            .addr()
            .to_ipv4_mapped()
            .zip(network.prefix_len().checked_sub(96))
            .and_then(|(address, prefix_len)| Ipv4Net::new(address, prefix_len).ok())
            .map_or(IpNet::V6(network), IpNet::V4),
        network => network,
    };
    if network != network.trunc() {
        return Err(format!(
            "{network} has host bits set: write {} for the network, or {} for the address",
            network.trunc(),
            network.addr()
        ));
    }
    Ok(network)
}

/// Warns about rules that do not do what they appear to.
fn warn_about_rules(rules: &RuleSet, policy_config: &PolicyConfig) {
    let deny_rules = || {
        rules
            .rules
            .iter()
            .filter(|rule| rule.action == AccessRuleAction::Deny)
    };
    if policy_config.dry_run
        && (deny_rules().next().is_some() || rules.default == DefaultAction::Deny)
    {
        warn!(
            "Traffic control runs in dry run mode, thus the node serves the clients that the \
             deny rules or the default action `deny` refuse, counts them, and charges \
             nothing for them"
        );
    }
    for forwarder in &rules.forwarders {
        if let Some(deny) = rules.deny_rule_holding_all_of(&forwarder.network) {
            warn!(
                "The deny rule {deny} decides for the listed forwarder {}: the node refuses \
                 every request that passes through it.",
                forwarder.label()
            );
        }
    }
    if !policy_config.dry_run
        && rules.default == DefaultAction::Deny
        && !rules.forwarders.is_empty()
    {
        warn!(
            "The default action is deny and forwarders are listed. {DEFAULT_DENY_WARNING} Each \
             user that a listed forwarder names needs an allow rule"
        );
    }
    for rule in deny_rules() {
        if let IpNet::V6(network) = &rule.network {
            let prefix_len = ipv6_prefix_len_of(network.addr(), policy_config.ipv6_prefix_len);
            if network.prefix_len() > prefix_len {
                warn!(
                    "The deny rule {} is longer than the IPv6 prefix length of a client \
                     (`ipv6-prefix-len`, {prefix_len}), thus the client can avoid it by moving \
                     to another address of its own prefix",
                    rule.network
                );
            }
        }
    }
}

/// Rejects a blocklist TTL above [`MAX_BLOCKLIST_TTL_SEC`].
fn validate_blocklist_ttls(
    connection_blocklist_ttl_sec: Option<u64>,
    proxy_blocklist_ttl_sec: Option<u64>,
) -> Result<(), String> {
    for (ttl_sec, name) in [
        (connection_blocklist_ttl_sec, "connection"),
        (proxy_blocklist_ttl_sec, "proxy"),
    ] {
        if let Some(ttl_sec) = ttl_sec.filter(|ttl_sec| *ttl_sec > MAX_BLOCKLIST_TTL_SEC) {
            return Err(format!(
                "The {name} blocklist TTL {ttl_sec} exceeds the maximum of \
                 {MAX_BLOCKLIST_TTL_SEC} seconds"
            ));
        }
    }
    Ok(())
}

/// The client that the policies count and the blocklists hold. An IPv4
/// client is its full address. An IPv6 client is the first `ipv6_prefix_len`
/// bits of its address, with the rest set to zero: the node cannot see how
/// long a client's own network prefix is, so it assumes the same length for
/// every IPv6 client. An IPv4 client seen as an IPv4-mapped IPv6 address
/// counts as that IPv4 address. See [`ipv6_prefix_len_of`] for the IPv6
/// addresses kept whole.
pub(crate) fn client_prefix(client: IpAddr, ipv6_prefix_len: u8) -> IpAddr {
    match client.to_canonical() {
        IpAddr::V6(address) => {
            let prefix_len = ipv6_prefix_len_of(address, ipv6_prefix_len);
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix_len.min(128)))
                .unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(u128::from(address) & mask))
        }
        IpAddr::V4(address) => IpAddr::V4(address),
    }
}

/// The shortest IPv6 prefix length accepted. The ranges that
/// [`ipv6_prefix_len_of`] keeps whole are set by at most the first 32 bits, so
/// that cutting any other address to 32 bits or more never lands it in one.
pub(crate) const MIN_IPV6_PREFIX_LEN: u8 = 32;

/// How many leading bits of `address` identify its client: `ipv6_prefix_len`,
/// or all 128 where unrelated clients share the leading bits. These are
/// `::/32`, with the unspecified, loopback and IPv4-compatible addresses,
/// link-local addresses (`fe80::/10`), Teredo addresses (`2001::/32`), and
/// the NAT64 prefixes in `64:ff9b::/32`, each of whose addresses carries one
/// IPv4 client.
pub(crate) fn ipv6_prefix_len_of(address: Ipv6Addr, ipv6_prefix_len: u8) -> u8 {
    let segments = address.segments();
    let kept_whole = segments[..2] == [0, 0]
        || segments[0] & 0xffc0 == 0xfe80
        || segments[..2] == [0x2001, 0]
        || segments[..2] == [0x64, 0xff9b];
    if kept_whole { 128 } else { ipv6_prefix_len }
}

/// The note for the allow rule `rule`, if it is an IPv6 rule longer than the
/// prefix that the policies count as one client, and no allow rule of `rules`
/// decides for that whole prefix. A block of the prefix is not lifted by the
/// rule, and a firewall that acts on its block line bans the whole prefix.
fn long_ipv6_allow_rule_note(rules: &RuleSet, rule: IpNet, ipv6_prefix_len: u8) -> Option<String> {
    let IpNet::V6(rule) = rule else {
        return None;
    };
    let client_prefix_len = ipv6_prefix_len_of(rule.addr(), ipv6_prefix_len);
    if rule.prefix_len() <= client_prefix_len {
        return None;
    }
    let client_prefix = Ipv6Net::new(rule.addr(), client_prefix_len)
        .expect("the prefix length is at most 128")
        .trunc();
    if rules
        .allow_rule_deciding_for(&IpNet::V6(client_prefix))
        .is_some()
    {
        return None;
    }
    Some(format!(
        "The policies count each IPv6 /{client_prefix_len} prefix as one client. A block of \
         {client_prefix} logs a block line for the whole prefix, so a firewall that acts on \
         the line also cuts off the addresses of this rule. The node itself still serves them."
    ))
}

/// The addresses that the blocklist key `client` stands for: one IPv4
/// address, or the IPv6 prefix that [`ipv6_prefix_len_of`] gives.
pub(crate) fn blocklist_key_network(client: IpAddr, ipv6_prefix_len: u8) -> IpNet {
    let prefix_len = match client {
        IpAddr::V4(_) => 32,
        IpAddr::V6(address) => ipv6_prefix_len_of(address, ipv6_prefix_len),
    };
    // The blocklist accepts no IPv6 prefix length above 128.
    IpNet::new(client, prefix_len).expect("the prefix length fits the address")
}

fn blocked(client: &Option<IpAddr>, blocklist: &BlockMap) -> bool {
    client.is_some_and(|client| {
        blocklist
            .get(&client)
            .is_some_and(|block| SystemTime::now() < block.expiration)
    })
}

/// Blocks a client for `ttl_secs`, counting it only when it was not already
/// blocked so that the gauge matches the blocklist length. A TTL of zero
/// blocks nothing, and so does a `decide` that returns `None`. Otherwise
/// `decide` returns whether to log. Returns whether to log the block: when a
/// block of the client in force came from a client that connects to this
/// node, once per block rather than once per breach, and again once the block
/// has expired.
fn insert_block(
    blocklist: &BlockMap,
    len_gauge: &IntGauge,
    client: IpAddr,
    ttl_secs: u64,
    reason: BlockReason,
    connects_to_this_node: bool,
    decide: impl FnOnce() -> Option<bool>,
) -> bool {
    if ttl_secs == 0 {
        return false;
    }
    let now = SystemTime::now();
    let expiration = now + Duration::from_secs(ttl_secs);
    let entry = blocklist.entry(client);
    // Asked under the entry lock, which `log_unlogged_blocks` and a rule
    // change also take, so that a block applied while dry run is turned off
    // is logged either here or there, and one applied while an allow rule
    // goes in is dropped either here or there.
    let Some(log) = decide() else {
        return false;
    };
    match entry {
        Entry::Vacant(entry) => {
            debug!("Adding client {client:?} to blocklist");
            len_gauge.inc();
            let log = log && connects_to_this_node;
            entry.insert(Block {
                expiration,
                reason,
                logged: log,
                connects_to_this_node,
            });
            log
        }
        Entry::Occupied(mut entry) => {
            let block = entry.get_mut();
            let active = now < block.expiration;
            // A breach never shortens an active block, so that the block lasts
            // at least as long as its log line told the firewall. The block
            // that sets the expiration gives the reason.
            let (expiration, reason) = if active && block.expiration > expiration {
                (block.expiration, block.reason)
            } else {
                (expiration, reason)
            };
            *block = Block {
                expiration,
                reason,
                logged: block.logged && active,
                connects_to_this_node: connects_to_this_node
                    || (active && block.connects_to_this_node),
            };
            let log = log && !block.logged;
            if log {
                block.logged = true;
            }
            log
        }
    }
}

/// The whole seconds, rounded up, from `now` until `expiration`, or `None`
/// once it has passed.
fn seconds_left(expiration: SystemTime, now: SystemTime) -> Option<u64> {
    let remaining = expiration.duration_since(now).ok()?;
    Some(remaining.as_secs_f64().ceil() as u64)
}

/// Waits for the next tick of a background loop, returning false once the
/// blocklist holding the loop's state has been dropped.
async fn tick(interval: &mut Interval, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        _ = interval.tick() => true,
        _ = shutdown.cancelled() => false,
    }
}

/// Drops expired blocklist entries and refreshes the length gauges.
async fn run_clear_blocklists_loop(
    clients: BlockMap,
    proxied_clients: BlockMap,
    metrics: Arc<TrafficControllerMetrics>,
    shutdown: CancellationToken,
) {
    let mut interval = tokio::time::interval(CLEAR_BLOCKLIST_INTERVAL);
    // A slow pass delays the next one rather than causing a burst of passes.
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while tick(&mut interval, &shutdown).await {
        let now = SystemTime::now();
        clients.retain(|_, block| now < block.expiration);
        proxied_clients.retain(|_, block| now < block.expiration);
        metrics
            .connection_ip_blocklist_len
            .set(clients.len() as i64);
        metrics
            .proxy_ip_blocklist_len
            .set(proxied_clients.len() as i64);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{collections::BTreeMap, net::Ipv4Addr};

    use super::*;
    use crate::log_capture::{CapturedLog, capture_plain, capture_plain_into};

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    impl ClientAccessManager {
        /// Blocks the key of the direct client `client`, as a policy response
        /// does after a breach of `client`.
        fn block_client(&self, client: IpAddr, reason: BlockReason) {
            let response = PolicyResponse {
                block_client: Some(client_prefix(client, self.blocklist.ipv6_prefix_len)),
                ..Default::default()
            };
            self.block(response, reason, Some(client));
        }

        /// Adds the rule, and returns where it went.
        fn added_at(
            &self,
            action: AccessRuleAction,
            network: IpNet,
        ) -> Result<AccessRuleAdded, String> {
            self.add_rule(action, network).map(|change| change.outcome)
        }

        /// Blocks `client`, which reached this node through a fullnode, as a
        /// policy response does.
        fn block_proxied_client(&self, client: IpAddr, reason: BlockReason) {
            let response = PolicyResponse {
                block_proxied_client: Some(client),
                ..Default::default()
            };
            self.block(response, reason, None);
        }

        /// Moves the expiration of every direct client's block into the past,
        /// as if its TTL had passed.
        pub(crate) fn expire_client_blocks(&self) {
            let past = SystemTime::now() - Duration::from_secs(1);
            for mut block in self.blocklist.clients.iter_mut() {
                block.expiration = past;
            }
        }

        /// When the block of the direct client `client` expires, if it has one.
        fn client_block_expiration(&self, client: IpAddr) -> Option<SystemTime> {
            self.blocklist
                .clients
                .get(&client)
                .map(|block| block.expiration)
        }
    }

    fn manager(policy_config: PolicyConfig) -> ClientAccessManager {
        ClientAccessManager::new(
            &policy_config,
            Arc::new(TrafficControllerMetrics::new_for_tests()),
        )
    }

    /// A policy config with no access rules, with `dry_run`, and with both
    /// blocklist TTLs set to `ttl_sec`.
    fn base_policy_config(dry_run: bool, ttl_sec: u64) -> PolicyConfig {
        PolicyConfig {
            connection_blocklist_ttl_sec: ttl_sec,
            proxy_blocklist_ttl_sec: ttl_sec,
            dry_run,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_blocked_client_is_refused_without_any_policy() {
        let manager = manager(base_policy_config(false, 120));
        assert!(manager.check(&Some(CLIENT), &None).is_served());

        manager.block_client(CLIENT, BlockReason::Spam);
        assert!(!manager.check(&Some(CLIENT), &None).is_served());

        manager.block_proxied_client(CLIENT, BlockReason::Spam);
        assert!(!manager.check(&None, &Some(CLIENT)).is_served());
        assert_eq!(manager.metrics.requests_blocked_at_protocol.get(), 2);
    }

    #[tokio::test]
    async fn a_block_ends_with_its_ttl() {
        let manager = manager(base_policy_config(false, 120));
        manager.block_client(CLIENT, BlockReason::Spam);
        manager.expire_client_blocks();
        assert!(manager.check(&Some(CLIENT), &None).is_served());
    }

    #[tokio::test]
    async fn a_breach_never_shortens_an_active_block() {
        let manager = manager(base_policy_config(false, 3600));
        manager.block_client(CLIENT, BlockReason::Spam);
        let first_expiration = manager.client_block_expiration(CLIENT).unwrap();

        manager.reconfigure(None, Some(60), None);
        manager.block_client(CLIENT, BlockReason::Spam);
        assert_eq!(
            manager.client_block_expiration(CLIENT),
            Some(first_expiration)
        );
    }

    /// Runs `act` while dry run goes off on another thread: after the rules
    /// without dry run are in force, and before the node logs the blocks that
    /// dry run kept from the log. Returns what both log.
    fn act_while_dry_run_goes_off(
        manager: &ClientAccessManager,
        act: impl FnOnce(),
    ) -> CapturedLog {
        let log = CapturedLog::default();
        std::thread::scope(|scope| {
            // Held, so that dry run going off waits once its rules are in force.
            let log_lines = manager.blocklist.log_lines.lock();
            let dry_run_off = scope.spawn(|| {
                capture_plain_into(&log, || manager.reconfigure(Some(false), None, None));
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while manager.dry_run() {
                assert!(std::time::Instant::now() < deadline, "dry run stays on");
                std::thread::sleep(Duration::from_millis(1));
            }
            capture_plain_into(&log, act);
            drop(log_lines);
            dry_run_off.join().unwrap();
        });
        log
    }

    /// The block line gives the block that the node keeps. Here a spam block
    /// that dry run kept from the log is in force, and a shorter TTL is set
    /// since. When dry run goes off, a breach comes after the new rules are in
    /// force, and before the blocks that dry run kept from the log are logged.
    /// The breach is shorter, so the node keeps the spam block, and the breach
    /// logs the line: with the reason and the seconds left of the spam block,
    /// as the listing gives them.
    #[tokio::test]
    async fn a_shorter_breach_logs_the_line_of_the_block_that_the_node_keeps() {
        for (breaching, key) in [
            (CLIENT, "10.0.0.1"),
            (v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 9]), "2001:db8:1:2::/64"),
        ] {
            let manager = manager(base_policy_config(true, 300));
            manager.block_client(breaching, BlockReason::Spam);
            manager.reconfigure(None, Some(120), None);
            let log = act_while_dry_run_goes_off(&manager, || {
                manager.block_client(breaching, BlockReason::Error);
            });

            let [listed] = manager.blocklist(10).clients.try_into().unwrap();
            assert_eq!(
                (listed.client.as_str(), listed.reason),
                (key, BlockReason::Spam)
            );
            assert!((299..=300).contains(&listed.seconds_left), "{listed:?}");
            let [line] = log.block_lines().try_into().unwrap();
            let (_, ttl_secs) = line
                .split_once(&format!(
                    "client_blocked client={key} reason=spam ttl_secs="
                ))
                .unwrap_or_else(|| panic!("{line}"));
            assert!(["299", "300"].contains(&ttl_secs), "{line}");
            assert!(!manager.check(&Some(breaching), &None).is_served());
            assert!(
                !log.lines().iter().any(|line| line.contains(" WARN ")),
                "{:#?}",
                log.lines()
            );
        }
    }

    #[tokio::test]
    async fn a_zero_ttl_blocks_nothing() {
        let manager = manager(base_policy_config(false, 0));
        manager.block_client(CLIENT, BlockReason::Spam);
        manager.block_proxied_client(CLIENT, BlockReason::Spam);
        assert!(manager.check(&Some(CLIENT), &Some(CLIENT)).is_served());
        assert_eq!(manager.metrics.connection_ip_blocklist_len.get(), 0);
        assert_eq!(manager.metrics.proxy_ip_blocklist_len.get(), 0);
    }

    #[tokio::test]
    async fn the_maximum_ttl_blocks() {
        let manager = manager(base_policy_config(false, MAX_BLOCKLIST_TTL_SEC));
        manager.block_client(CLIENT, BlockReason::Spam);
        manager.block_proxied_client(CLIENT, BlockReason::Spam);
        assert!(!manager.check(&Some(CLIENT), &None).is_served());
        assert!(!manager.check(&None, &Some(CLIENT)).is_served());
    }

    #[tokio::test]
    #[should_panic(expected = "The connection blocklist TTL 2592001 exceeds the maximum")]
    async fn a_connection_blocklist_ttl_above_the_maximum_is_rejected() {
        manager(PolicyConfig {
            connection_blocklist_ttl_sec: MAX_BLOCKLIST_TTL_SEC + 1,
            ..base_policy_config(false, 120)
        });
    }

    #[tokio::test]
    #[should_panic(expected = "The proxy blocklist TTL 2592001 exceeds the maximum")]
    async fn a_proxy_blocklist_ttl_above_the_maximum_is_rejected() {
        manager(PolicyConfig {
            proxy_blocklist_ttl_sec: MAX_BLOCKLIST_TTL_SEC + 1,
            ..base_policy_config(false, 120)
        });
    }

    #[tokio::test]
    async fn dry_run_serves_a_blocked_client_and_counts_it() {
        let manager = manager(base_policy_config(true, 120));
        manager.block_client(CLIENT, BlockReason::Spam);
        assert!(manager.check(&Some(CLIENT), &None).is_served());
        assert_eq!(manager.metrics.num_dry_run_blocked_requests.get(), 1);

        manager.reconfigure(Some(false), None, None);
        assert!(!manager.check(&Some(CLIENT), &None).is_served());
    }

    #[tokio::test]
    async fn dropping_the_blocklist_stops_its_cleanup_task() {
        let manager = manager(base_policy_config(false, 120));
        let shutdown = manager.blocklist.shutdown.clone();
        assert!(!shutdown.is_cancelled());
        drop(manager);
        assert!(shutdown.is_cancelled());
    }

    fn v6(segments: [u16; 8]) -> IpAddr {
        IpAddr::V6(Ipv6Addr::from(segments))
    }

    #[test]
    fn the_seconds_left_of_a_block_are_rounded_up() {
        let now = SystemTime::now();
        assert_eq!(
            seconds_left(now + Duration::from_millis(299_001), now),
            Some(300)
        );
        assert_eq!(seconds_left(now + Duration::from_secs(300), now), Some(300));
        assert_eq!(seconds_left(now - Duration::from_millis(1), now), None);
    }

    #[tokio::test]
    async fn a_check_decides_by_the_dry_run_of_the_rules_it_loaded() {
        let manager = manager(PolicyConfig {
            dry_run: true,
            ..with_rules(&[], &[], DefaultAction::Deny)
        });
        // A check that loaded the rules before a change that turns the default
        // action deny and dry run off, and decides after the change.
        let rules = manager.rules.load_full();
        manager.set_default_action(DefaultAction::Limit);
        manager.reconfigure(Some(false), None, None);
        assert_eq!(
            manager.check_with_rules(&rules, &Some(CLIENT), &None),
            ClientAccess::Allowed
        );
    }

    /// A policy config with the access rules `rules`, in this order.
    fn with_ordered_rules(
        rules: &[(AccessRuleAction, &str)],
        default: DefaultAction,
    ) -> PolicyConfig {
        PolicyConfig {
            access_rules: AccessRules {
                rules: rules
                    .iter()
                    .map(|(action, network)| AccessRule {
                        action: *action,
                        network: network.to_string(),
                    })
                    .collect(),
                default,
                ..Default::default()
            },
            ..base_policy_config(false, 120)
        }
    }

    /// The allow rules `allow` and the deny rules `deny` in a valid order: the
    /// rule with the longer prefix first. A rule that does not parse comes
    /// first, and keeps its place among the others.
    pub(crate) fn rules_in_a_valid_order(allow: &[&str], deny: &[&str]) -> Vec<AccessRule> {
        let mut rules: Vec<_> = allow
            .iter()
            .map(|network| (AccessRuleAction::Allow, *network))
            .chain(
                deny.iter()
                    .map(|network| (AccessRuleAction::Deny, *network)),
            )
            .collect();
        rules.sort_by_key(|(_, network)| {
            std::cmp::Reverse(
                parse_access_rule(network).map_or(u8::MAX, |network| network.prefix_len()),
            )
        });
        rules
            .into_iter()
            .map(|(action, network)| AccessRule {
                action,
                network: network.to_string(),
            })
            .collect()
    }

    /// A policy config with the allow rules `allow` and the deny rules `deny`
    /// in a valid order, see [`rules_in_a_valid_order`].
    fn with_rules(allow: &[&str], deny: &[&str], default: DefaultAction) -> PolicyConfig {
        PolicyConfig {
            access_rules: AccessRules {
                rules: rules_in_a_valid_order(allow, deny),
                default,
                ..Default::default()
            },
            ..base_policy_config(false, 120)
        }
    }

    fn ip(address: &str) -> Option<IpAddr> {
        Some(address.parse().unwrap())
    }

    /// Rules nested three deep, in IPv4 and in IPv6, with the narrower
    /// network first.
    #[tokio::test]
    async fn nested_rules_decide_by_the_first_match_in_both_families() {
        let manager = manager(with_rules(
            &["10.0.0.0/16", "10.0.1.7", "2001:db8::/32"],
            &["10.0.1.0/24", "2001:db8:1::/48"],
            DefaultAction::Limit,
        ));
        for (client, access) in [
            ("10.0.2.1", ClientAccess::Allowed),
            ("10.0.1.1", ClientAccess::Refused),
            ("::ffff:10.0.1.1", ClientAccess::Refused),
            ("10.0.1.7", ClientAccess::Allowed),
            ("::ffff:10.0.1.7", ClientAccess::Allowed),
            ("2001:db8:2::1", ClientAccess::Allowed),
            ("2001:db8:1::1", ClientAccess::Refused),
            ("10.1.0.1", ClientAccess::Limited),
        ] {
            assert_eq!(manager.check(&ip(client), &None), access, "{client}");
        }
        assert_eq!(manager.metrics.allow_rule_requests.get(), 4);
        assert_eq!(manager.metrics.deny_rule_requests.get(), 3);
    }

    #[tokio::test]
    async fn a_network_rule_covers_the_addresses_inside_it_only() {
        let manager = manager(with_rules(
            &["198.51.100.0/24", "2001:db8::/32"],
            &[],
            DefaultAction::Deny,
        ));
        assert_eq!(
            manager.check(&ip("198.51.100.7"), &None),
            ClientAccess::Allowed
        );
        assert_eq!(
            manager.check(&ip("198.51.101.7"), &None),
            ClientAccess::Refused
        );
        assert_eq!(
            manager.check(&ip("2001:db8:1::1"), &None),
            ClientAccess::Allowed
        );
        assert_eq!(
            manager.check(&ip("2001:db9::1"), &None),
            ClientAccess::Refused
        );
    }

    #[tokio::test]
    async fn an_ipv4_mapped_address_matches_the_ipv4_rule() {
        let manager = manager(with_rules(
            &["10.0.0.1"],
            &["::ffff:10.0.0.2"],
            DefaultAction::Limit,
        ));
        assert_eq!(
            manager.check(&ip("::ffff:10.0.0.1"), &None),
            ClientAccess::Allowed
        );
        assert_eq!(manager.check(&ip("10.0.0.2"), &None), ClientAccess::Refused);
    }

    #[tokio::test]
    async fn an_ipv6_rule_of_128_bits_matches_one_address() {
        let manager = manager(with_rules(&["2001:db8::1/128"], &[], DefaultAction::Deny));
        assert_eq!(
            manager.check(&ip("2001:db8::1"), &None),
            ClientAccess::Allowed
        );
        assert_eq!(
            manager.check(&ip("2001:db8::2"), &None),
            ClientAccess::Refused
        );
    }

    /// The warnings the node logs at startup for `policy_config`.
    fn startup_warnings(policy_config: PolicyConfig) -> Vec<String> {
        capture_plain(|| drop(manager(policy_config)))
            .lines()
            .into_iter()
            .filter(|line| line.contains("WARN"))
            .collect()
    }

    #[tokio::test]
    async fn deny_rules_or_the_default_deny_under_dry_run_are_warned_about() {
        let warnings = startup_warnings(PolicyConfig {
            dry_run: true,
            ..with_rules(&[], &["192.0.2.0/24"], DefaultAction::Limit)
        });
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("dry run mode"), "{warnings:?}");

        let warnings = startup_warnings(PolicyConfig {
            dry_run: true,
            ..with_rules(&[], &[], DefaultAction::Deny)
        });
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("dry run mode"), "{warnings:?}");

        // Dry run does not change what an allow rule does.
        let warnings = startup_warnings(PolicyConfig {
            dry_run: true,
            ..with_rules(&["192.0.2.1"], &[], DefaultAction::Limit)
        });
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn an_ipv6_deny_rule_longer_than_the_client_prefix_is_warned_about() {
        let warnings = startup_warnings(with_rules(
            &[],
            &["2001:db8::/48", "2001:db8:2::/64", "2001:db8:1::1/128"],
            DefaultAction::Limit,
        ));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("The deny rule 2001:db8:1::1/128 is longer"),
            "{warnings:?}"
        );
    }

    fn with_forwarders(forwarders: &[&str]) -> PolicyConfig {
        add_forwarders(forwarders, with_rules(&[], &[], DefaultAction::Limit))
    }

    /// `policy_config` with `forwarders` as its forwarders.
    fn add_forwarders(forwarders: &[&str], mut policy_config: PolicyConfig) -> PolicyConfig {
        policy_config.access_rules.forwarders = forwarders
            .iter()
            .map(|rule| Forwarder::new(*rule))
            .collect();
        policy_config
    }

    /// The request headers that carry each of `values` as a field of
    /// `x-forwarded-for`, built over the raw bytes so that a test can send
    /// what the gRPC metadata API refuses.
    fn x_forwarded_for(values: &[&[u8]]) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        for value in values {
            headers.append(
                "x-forwarded-for",
                http::HeaderValue::from_bytes(value).expect("a valid header value"),
            );
        }
        headers
    }

    impl ClientAccessManager {
        /// The client that a request resolves to, and whether the node serves
        /// it, for a request from `peer` that carries each of `values` as a
        /// field of `x-forwarded-for`.
        fn resolve_and_check(
            &self,
            peer: Option<IpAddr>,
            values: &[&[u8]],
        ) -> (RequestClient, ClientAccess) {
            let resolution = self.resolve_client(peer, &x_forwarded_for(values));
            let access = self.check_resolved(&resolution.client);
            (resolution.client, access)
        }
    }

    /// The client that `manager` takes for a request that `peer` sent with the
    /// `x-forwarded-for` fields `values`.
    fn resolved_client(
        manager: &ClientAccessManager,
        peer: Option<IpAddr>,
        values: &[&[u8]],
    ) -> Option<IpAddr> {
        manager.resolve_and_check(peer, values).0.ip()
    }

    fn named_by_forwarder(user: &str) -> RequestClient {
        named_by("10.0.0.5", user)
    }

    fn chain_of(forwarders: &[&str]) -> ForwarderChain {
        let mut chain = ForwarderChain::empty();
        for forwarder in forwarders {
            chain.push(forwarder.parse::<IpAddr>().unwrap().to_canonical());
        }
        chain
    }

    fn named_by(forwarder: &str, user: &str) -> RequestClient {
        RequestClient::NamedByForwarder {
            forwarders: chain_of(&[forwarder]),
            user: user.parse().unwrap(),
        }
    }

    /// A request that the walk over `forwarders` stopped in, with `forwarder`
    /// as the client.
    fn taken_as_client(forwarders: &[&str], forwarder: &str) -> RequestClient {
        RequestClient::ForwarderTakenAsClient {
            forwarders: chain_of(forwarders),
            forwarder: forwarder.parse::<IpAddr>().unwrap().to_canonical(),
        }
    }

    /// A request that the connecting `forwarder` sent with no usable header.
    fn forwarder_as_client(forwarder: &str) -> RequestClient {
        taken_as_client(&[forwarder], forwarder)
    }

    /// What `manager` counted for the forwarder requests that named no
    /// client, by reason: no header, too few entries, not an address, not a
    /// user.
    fn naming_no_user(manager: &ClientAccessManager) -> [u64; 4] {
        [
            NoUserReason::NoHeader,
            NoUserReason::TooFewEntries,
            NoUserReason::NotAnAddress,
            NoUserReason::NotAUser,
        ]
        .map(|reason| manager.metrics.naming_no_user_total(reason.label()))
    }

    #[tokio::test]
    async fn a_forwarder_request_is_the_client_it_names() {
        let manager = manager(with_forwarders(&["::ffff:10.0.0.0/120"]));
        assert_eq!(
            manager.access_rules().forwarders,
            [Forwarder::new("10.0.0.0/24")]
        );
        let forwarded = |header: &[u8]| resolved_client(&manager, ip("10.0.0.5"), &[header]);
        assert_eq!(forwarded(b"198.51.100.7"), ip("198.51.100.7"));
        assert_eq!(forwarded(b" 2001:db8::1 "), ip("2001:db8::1"));
        assert_eq!(forwarded(b"::ffff:198.51.100.7"), ip("198.51.100.7"));
        // The entry that the node selects: the last, whatever the client wrote
        // before it, in one field or in several, and with a port.
        assert_eq!(forwarded(b"203.0.113.9, 198.51.100.7"), ip("198.51.100.7"));
        assert_eq!(forwarded(b"198.51.100.7:8080"), ip("198.51.100.7"));
        assert_eq!(forwarded(b"[2001:db8::1]:8080"), ip("2001:db8::1"));
        assert_eq!(
            resolved_client(&manager, ip("10.0.0.5"), &[b"203.0.113.9", b"198.51.100.7"]),
            ip("198.51.100.7")
        );
        assert_eq!(manager.metrics.forwarded_requests_total(), 7);
        assert_eq!(naming_no_user(&manager), [0; 4]);
        // A forwarder that reaches the node as an IPv4-mapped IPv6 address is
        // still the forwarder.
        assert_eq!(
            resolved_client(&manager, ip("::ffff:10.0.0.5"), &[b"198.51.100.7"]),
            ip("198.51.100.7")
        );
    }

    /// The warnings that the node logs while `f` runs.
    fn warnings_of(f: impl FnOnce()) -> Vec<String> {
        capture_plain(f)
            .lines()
            .into_iter()
            .filter(|line| line.contains("WARN"))
            .collect()
    }

    /// The client that `manager` takes for a request that `peer` sent with the
    /// `x-forwarded-for` fields `values`, whether it serves the request, and
    /// the warnings that the node logs for it.
    fn client_and_warnings(
        manager: &ClientAccessManager,
        peer: &str,
        values: &[&[u8]],
    ) -> ((RequestClient, ClientAccess), Vec<String>) {
        let mut client = None;
        let warnings = warnings_of(|| client = Some(manager.resolve_and_check(ip(peer), values)));
        (client.unwrap(), warnings)
    }

    /// A forwarder request with no header has the forwarder as its client, is
    /// counted by its reason and logs a warning.
    #[tokio::test]
    async fn a_forwarder_request_with_no_header_has_the_forwarder_as_client_and_logs_a_warning() {
        let manager = manager(with_forwarders(&["10.0.0.5"]));
        let (request, warnings) = client_and_warnings(&manager, "10.0.0.5", &[]);
        assert_eq!(
            request,
            (forwarder_as_client("10.0.0.5"), ClientAccess::Limited)
        );
        let [line] = warnings.try_into().unwrap();
        assert!(
            line.ends_with(
                "The forwarder 10.0.0.5 sent no x-forwarded-for header. The node takes the \
                 forwarder 10.0.0.5 as the client"
            ),
            "{line}"
        );
        assert_eq!(naming_no_user(&manager), [1, 0, 0, 0]);
        assert_eq!(manager.metrics.unresolved_client_requests.get(), 0);
        assert_eq!(manager.metrics.forwarded_requests_total(), 0);
    }

    /// A header that is there and names no address: one warning, whole, and
    /// one count under its reason. A repeated header is entries, so the last one
    /// decides.
    #[tokio::test]
    async fn a_forwarder_request_whose_header_names_no_address_takes_the_forwarder_as_client() {
        for (values, warning) in [
            (
                &[&b"not-an-address"[..]][..],
                r#"The forwarder 10.0.0.5 named "not-an-address" in x-forwarded-for, which is not an IP address. The node takes the forwarder 10.0.0.5 as the client"#,
            ),
            (
                &[b""],
                r#"The forwarder 10.0.0.5 named "" in x-forwarded-for, which is not an IP address. The node takes the forwarder 10.0.0.5 as the client"#,
            ),
            (
                &[b"198.51.100.7, 198.51.100.8, not-an-address"],
                r#"The forwarder 10.0.0.5 named "not-an-address" in x-forwarded-for, which is not an IP address. The node takes the forwarder 10.0.0.5 as the client"#,
            ),
            (
                &[b"198.51.100.7", b"not-an-address"],
                r#"The forwarder 10.0.0.5 named "not-an-address" in x-forwarded-for, which is not an IP address. The node takes the forwarder 10.0.0.5 as the client"#,
            ),
        ] {
            let manager = manager(with_forwarders(&["10.0.0.5"]));
            let (request, warnings) = client_and_warnings(&manager, "10.0.0.5", values);
            assert_eq!(
                request,
                (forwarder_as_client("10.0.0.5"), ClientAccess::Limited)
            );
            let [line] = warnings.try_into().unwrap();
            assert!(line.ends_with(warning), "{line}");
            assert_eq!(naming_no_user(&manager), [0, 0, 1, 0]);
            assert_eq!(manager.metrics.unresolved_client_requests.get(), 0);
            assert_eq!(manager.metrics.forwarded_requests_total(), 0);
        }
    }

    #[tokio::test]
    async fn a_forwarder_that_names_an_unspecified_address_is_the_client() {
        let manager = manager(with_forwarders(&["10.0.0.5", "10.0.1.0/24"]));
        for user in ["0.0.0.0", "::", "::ffff:0.0.0.0"] {
            manager.warnings.last_line.lock().clear();
            let (request, warnings) = client_and_warnings(&manager, "10.0.0.5", &[user.as_bytes()]);
            assert_eq!(
                request,
                (forwarder_as_client("10.0.0.5"), ClientAccess::Limited),
                "{user}"
            );
            let [warning] = warnings.try_into().unwrap();
            let named = user.parse::<IpAddr>().unwrap().to_canonical();
            assert!(
                warning.ends_with(&format!(
                    "The forwarder 10.0.0.5 named {named}, an unspecified address, as its \
                     client. The node takes the forwarder 10.0.0.5 as the client"
                )),
                "{warning}"
            );
        }
        assert_eq!(manager.metrics.forwarded_requests_total(), 0);
        assert_eq!(naming_no_user(&manager), [0, 0, 0, 3]);
        // A client that is no forwarder is not warned about, nor counted.
        let (request, warnings) = client_and_warnings(&manager, "10.0.0.6", &[b"0.0.0.0"]);
        assert_eq!(
            request,
            (
                RequestClient::Direct("10.0.0.6".parse().unwrap()),
                ClientAccess::Limited
            )
        );
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(naming_no_user(&manager), [0, 0, 0, 3]);
    }

    /// A forwarder that names itself is the client, in any written form. An
    /// address that another entry or the same network holds is the next step,
    /// which finds no more entries: the forwarder that the entry names is the
    /// client.
    #[tokio::test]
    async fn a_forwarder_that_names_itself_is_the_client() {
        let manager = manager(with_forwarders(&["10.0.0.5", "10.0.1.0/24"]));
        for user in ["10.0.0.5", "::ffff:10.0.0.5", "10.0.0.5:8080"] {
            assert_eq!(
                manager.resolve_and_check(ip("10.0.0.5"), &[user.as_bytes()]),
                (named_by("10.0.0.5", "10.0.0.5"), ClientAccess::Limited),
                "{user}"
            );
        }
        assert_eq!(manager.metrics.forwarded_requests_total(), 3);
        assert_eq!(manager.metrics.unresolved_client_requests.get(), 0);
        let (request, warnings) = client_and_warnings(&manager, "10.0.0.5", &[b"10.0.1.7"]);
        assert_eq!(
            request,
            (
                taken_as_client(&["10.0.0.5", "10.0.1.7"], "10.0.1.7"),
                ClientAccess::Limited
            )
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    /// The config of the indexer and GraphQL tests that run on loopback: the
    /// service connects from `127.0.0.1` or `::1`, and names a user that
    /// connects to it from `127.0.0.2`.
    #[tokio::test]
    async fn a_user_on_loopback_that_is_no_forwarder_is_taken() {
        let manager = manager(add_forwarders(
            &["127.0.0.1", "::1"],
            with_rules(&[], &["127.0.0.2"], DefaultAction::Limit),
        ));
        assert_eq!(
            manager.resolve_and_check(ip("127.0.0.1"), &[b"127.0.0.2"]),
            (named_by("127.0.0.1", "127.0.0.2"), ClientAccess::Refused)
        );
        // A forwarder that connects over loopback, also as an IPv4-mapped
        // address, may name a loopback address.
        for forwarder in ["::1", "::ffff:127.0.0.1"] {
            let named = manager.resolve_and_check(ip(forwarder), &[b"127.0.0.3"]);
            assert_eq!(
                named,
                (named_by(forwarder, "127.0.0.3"), ClientAccess::Limited),
                "{forwarder}"
            );
        }
        // `127.0.0.1` is a forwarder: the next step finds no more entries.
        assert_eq!(
            manager.resolve_and_check(ip("::1"), &[b"127.0.0.1"]),
            (
                taken_as_client(&["::1", "127.0.0.1"], "127.0.0.1"),
                ClientAccess::Limited
            )
        );
        // A forwarder that does not connect over loopback names no loopback
        // address.
        let manager = self::manager(with_forwarders(&["10.0.0.5"]));
        let (request, warnings) = client_and_warnings(&manager, "10.0.0.5", &[b"127.0.0.2"]);
        assert_eq!(
            request,
            (forwarder_as_client("10.0.0.5"), ClientAccess::Limited)
        );
        let [warning] = warnings.try_into().unwrap();
        assert!(
            warning.ends_with(
                "The forwarder 10.0.0.5 named 127.0.0.2, a loopback address, as its client, but \
                 it does not connect over loopback itself. The node takes the forwarder \
                 10.0.0.5 as the client"
            ),
            "{warning}"
        );
    }

    /// The node ignores every header from a client that is no forwarder, also
    /// when no forwarder is listed, and counts and logs nothing for it.
    #[tokio::test]
    async fn the_header_of_another_client_is_ignored() {
        let manager = manager(with_forwarders(&["10.0.0.5"]));
        assert_eq!(
            resolved_client(&manager, ip("10.0.0.6"), &[b"198.51.100.7"]),
            ip("10.0.0.6")
        );
        let mut headers = x_forwarded_for(&[b"198.51.100.7"]);
        headers.append("x-iota-client-ip", "198.51.100.8".parse().unwrap());
        let resolution = manager.resolve_client(ip("10.0.0.6"), &headers);
        assert_eq!(
            resolution.client,
            RequestClient::Direct("10.0.0.6".parse().unwrap())
        );
        assert_eq!(
            *resolution.status(),
            ClientIpStatus::Ok("10.0.0.6".parse().unwrap())
        );
        let manager = self::manager(with_forwarders(&[]));
        let warnings = warnings_of(|| {
            assert_eq!(
                resolved_client(&manager, ip("10.0.0.5"), &[b"198.51.100.7"]),
                ip("10.0.0.5")
            );
        });
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(manager.metrics.forwarded_requests_total(), 0);
        assert_eq!(naming_no_user(&manager), [0; 4]);
    }

    /// A request with no peer address has no client and is not checked.
    #[tokio::test]
    async fn a_request_with_no_peer_address_is_refused_by_its_status() {
        let manager = manager(with_forwarders(&["10.0.0.5"]));
        let resolution = manager.resolve_client(None, &x_forwarded_for(&[b"198.51.100.7"]));
        assert_eq!(resolution.client, RequestClient::NoPeer);
        assert_eq!(*resolution.status(), ClientIpStatus::SocketAddrMissing);
        assert!(resolution.status().should_refuse_request());
        assert_eq!(
            manager.check_resolved(&resolution.client),
            ClientAccess::Refused
        );
        assert_eq!(manager.metrics.unresolved_client_requests.get(), 0);
    }

    /// A selected entry that is not UTF-8 is a refusal of the request, with
    /// its own text. The bytes of the other entries do not matter.
    #[tokio::test]
    async fn an_unreadable_selected_entry_is_a_refusal() {
        let manager = manager(with_forwarders(&["10.0.0.5"]));
        let resolution =
            manager.resolve_client(ip("10.0.0.5"), &x_forwarded_for(&[b"10.0.0.1, \x80"]));
        assert_eq!(
            *resolution.status(),
            ClientIpStatus::ForwarderEntryNotUtf8 {
                forwarder: "10.0.0.5".parse().unwrap(),
                header: "x-forwarded-for".to_string(),
            }
        );
        assert!(resolution.status().should_refuse_request());
        assert_eq!(
            resolution.status().to_string(),
            "The x-forwarded-for entry this node selects is not valid UTF-8."
        );
        assert_eq!(naming_no_user(&manager), [0; 4]);
        assert_eq!(
            resolved_client(&manager, ip("10.0.0.5"), &[b"\x80, 198.51.100.7"]),
            ip("198.51.100.7")
        );
    }

    #[tokio::test]
    async fn a_deny_rule_of_the_forwarder_refuses_the_users_it_names_and_a_policy_block_refuses_only_its_own_requests()
     {
        let forwarder: IpAddr = "10.0.0.5".parse().unwrap();
        let user_request = |manager: &ClientAccessManager| {
            manager.resolve_and_check(Some(forwarder), &[b"198.51.100.7"])
        };
        let manager = manager(add_forwarders(
            &["10.0.0.5"],
            with_rules(&[], &["10.0.0.5"], DefaultAction::Limit),
        ));
        assert_eq!(
            user_request(&manager),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Refused)
        );
        assert_eq!(manager.metrics.deny_rule_requests.get(), 1);

        let manager = self::manager(with_forwarders(&["10.0.0.5"]));
        assert_eq!(
            user_request(&manager),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Limited)
        );
        // A block that a policy gives the key of the forwarder refuses the
        // requests that take it as the client, and no request that names a
        // user.
        manager.block_client(forwarder, BlockReason::Spam);
        assert_eq!(
            no_header_request(&manager, "10.0.0.5"),
            ClientAccess::Refused
        );
        assert_eq!(
            user_request(&manager),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Limited)
        );
        assert_eq!(manager.metrics.blocklist_requests.get(), 1);
        assert_eq!(manager.metrics.requests_blocked_at_protocol.get(), 1);
    }

    #[tokio::test]
    async fn under_dry_run_a_refused_forwarder_is_counted_and_its_user_checked() {
        let mut policy_config = add_forwarders(
            &["10.0.0.5"],
            with_rules(
                &["198.51.100.9"],
                &["10.0.0.5", "198.51.100.7"],
                DefaultAction::Limit,
            ),
        );
        policy_config.dry_run = true;
        let manager = manager(policy_config);
        let user_request = |user: &[u8]| manager.resolve_and_check(ip("10.0.0.5"), &[user]);
        assert_eq!(
            user_request(b"198.51.100.8"),
            (named_by_forwarder("198.51.100.8"), ClientAccess::Allowed)
        );
        assert_eq!(manager.metrics.num_dry_run_deny_rule_requests.get(), 1);
        // Enforcement would refuse the request once, for the forwarder, so dry
        // run counts it once too, although the user has a deny rule as well.
        assert_eq!(
            user_request(b"198.51.100.7"),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Allowed)
        );
        assert_eq!(manager.metrics.num_dry_run_deny_rule_requests.get(), 2);
        // The user is still checked: its allow rule serves it.
        assert_eq!(
            user_request(b"198.51.100.9"),
            (named_by_forwarder("198.51.100.9"), ClientAccess::Allowed)
        );
        assert_eq!(manager.metrics.allow_rule_requests.get(), 1);
        assert_eq!(manager.metrics.num_dry_run_deny_rule_requests.get(), 3);
        assert_eq!(manager.metrics.requests_blocked_at_protocol.get(), 0);
        assert_eq!(manager.metrics.forwarded_requests_total(), 3);
    }

    #[tokio::test]
    async fn a_request_that_the_forwarder_check_refuses_is_not_counted_as_forwarded() {
        let manager = manager(add_forwarders(
            &["10.0.0.5"],
            with_rules(&[], &["10.0.0.5"], DefaultAction::Limit),
        ));
        assert_eq!(
            manager
                .resolve_and_check(ip("10.0.0.5"), &[b"198.51.100.7"])
                .1,
            ClientAccess::Refused
        );
        assert_eq!(manager.metrics.forwarded_requests_total(), 0);
    }

    /// The default action decides for the client of the request: a user that
    /// a forwarder names, or the forwarder when the walk stopped at it. A
    /// request of the forwarder needs an allow rule for it.
    #[tokio::test]
    async fn the_default_action_decides_for_the_client_of_a_forwarder_request() {
        let manager = manager(add_forwarders(
            &["10.0.0.5"],
            with_rules(&["198.51.100.7"], &[], DefaultAction::Deny),
        ));
        assert_eq!(
            manager.resolve_and_check(ip("10.0.0.5"), &[b"198.51.100.7"]),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Allowed)
        );
        assert_eq!(
            manager.resolve_and_check(ip("10.0.0.5"), &[b"198.51.100.8"]),
            (named_by_forwarder("198.51.100.8"), ClientAccess::Refused)
        );
        assert_eq!(manager.metrics.default_deny_requests.get(), 1);
        assert_eq!(
            manager.resolve_and_check(ip("10.0.0.5"), &[]),
            (forwarder_as_client("10.0.0.5"), ClientAccess::Refused)
        );
        assert_eq!(manager.metrics.default_deny_requests.get(), 2);
        assert_eq!(manager.metrics.requests_blocked_at_protocol.get(), 2);
        assert_eq!(manager.metrics.forwarded_requests_total(), 2);
    }

    #[tokio::test]
    async fn the_user_that_a_forwarder_names_goes_through_the_rules_on_its_own() {
        // A longer allow rule of the forwarder decides over the deny rule of
        // its network, and serves none of its users.
        let manager = manager(add_forwarders(
            &["10.0.0.5"],
            with_rules(
                &["10.0.0.5"],
                &["10.0.0.0/24", "198.51.100.7"],
                DefaultAction::Limit,
            ),
        ));
        let user_access = |user: &[u8]| manager.resolve_and_check(ip("10.0.0.5"), &[user]).1;
        assert_eq!(user_access(b"198.51.100.7"), ClientAccess::Refused);
        assert_eq!(user_access(b"198.51.100.8"), ClientAccess::Limited);
        manager
            .add_rule(
                AccessRuleAction::Allow,
                parse_access_rule("198.51.100.8").unwrap(),
            )
            .unwrap();
        assert_eq!(user_access(b"198.51.100.8"), ClientAccess::Allowed);
        assert_eq!(manager.metrics.allow_rule_requests.get(), 1);
        // The allow rule of the forwarder serves the request that takes the
        // forwarder as the client.
        assert_eq!(
            manager.resolve_and_check(ip("10.0.0.5"), &[]),
            (forwarder_as_client("10.0.0.5"), ClientAccess::Allowed)
        );
        assert_eq!(manager.metrics.allow_rule_requests.get(), 2);
    }

    #[tokio::test]
    async fn a_deny_rule_inside_an_allowed_network_refuses_a_forwarder_or_a_user() {
        let manager = manager(add_forwarders(
            &["10.0.0.0/24"],
            with_rules(
                &["10.0.0.0/24", "198.51.100.0/24"],
                &["10.0.0.6", "198.51.100.7"],
                DefaultAction::Limit,
            ),
        ));
        let access =
            |forwarder: &str, user: &[u8]| manager.resolve_and_check(ip(forwarder), &[user]).1;
        assert_eq!(access("10.0.0.5", b"198.51.100.7"), ClientAccess::Refused);
        assert_eq!(access("10.0.0.5", b"198.51.100.8"), ClientAccess::Allowed);
        assert_eq!(access("10.0.0.6", b"198.51.100.8"), ClientAccess::Refused);
        assert_eq!(manager.metrics.forwarded_requests_total(), 2);
    }

    #[tokio::test]
    async fn a_forwarded_request_is_decided_on_one_snapshot_of_the_rules() {
        // The rules in force have no forwarders and no deny rules. Each
        // snapshot below has a forwarder and some deny rules, and the decision
        // must follow the snapshot alone.
        let manager = manager(with_forwarders(&[]));
        let snapshot = |deny: &[&str]| RuleSet {
            rules: deny
                .iter()
                .map(|rule| Rule {
                    action: AccessRuleAction::Deny,
                    network: parse_access_rule(rule).unwrap(),
                })
                .collect(),
            default: DefaultAction::Limit,
            forwarders: parse_forwarders(&[Forwarder::new("10.0.0.5")]).unwrap(),
            max_hops: 1,
            dry_run: false,
        };
        let user_request = |rules: &RuleSet| {
            let resolution = manager.resolve_client_with_rules(
                rules,
                ip("10.0.0.5"),
                &x_forwarded_for(&[b"198.51.100.7"]),
            );
            let access = manager.check_resolved_with_rules(rules, &resolution.client);
            (resolution.client, access)
        };
        assert_eq!(
            user_request(&snapshot(&[])),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Limited)
        );
        assert_eq!(
            user_request(&snapshot(&["10.0.0.5"])),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Refused)
        );
        assert_eq!(
            user_request(&snapshot(&["198.51.100.7"])),
            (named_by_forwarder("198.51.100.7"), ClientAccess::Refused)
        );
    }

    /// A request that `forwarder` sends for itself, with no header: the
    /// forwarder is the client.
    fn no_header_request(manager: &ClientAccessManager, forwarder: &str) -> ClientAccess {
        let (client, access) = manager.resolve_and_check(ip(forwarder), &[]);
        assert_eq!(client, forwarder_as_client(forwarder));
        access
    }

    /// A request in which `forwarder` names `user`.
    fn forwarded_request(
        manager: &ClientAccessManager,
        forwarder: &str,
        user: &str,
    ) -> ClientAccess {
        let (client, access) = manager.resolve_and_check(ip(forwarder), &[user.as_bytes()]);
        assert_eq!(client, named_by(forwarder, user));
        access
    }

    /// A forwarder's request with no header is a request of the forwarder: an
    /// allow rule for it serves the request, and under the default action deny
    /// the request is refused without one.
    #[tokio::test]
    async fn a_forwarder_request_with_no_header_is_decided_as_a_request_of_the_forwarder() {
        for (allow, default, access) in [
            (&[][..], DefaultAction::Limit, ClientAccess::Limited),
            (&[][..], DefaultAction::Deny, ClientAccess::Refused),
            (
                &["10.0.0.5"][..],
                DefaultAction::Limit,
                ClientAccess::Allowed,
            ),
            (
                &["10.0.0.5"][..],
                DefaultAction::Deny,
                ClientAccess::Allowed,
            ),
        ] {
            let manager = self::manager(add_forwarders(
                &["10.0.0.5"],
                with_rules(allow, &[], default),
            ));
            assert_eq!(
                no_header_request(&manager, "10.0.0.5"),
                access,
                "{allow:?} {default:?}"
            );
            // The same address as a direct client is decided alike.
            assert_eq!(
                manager.check(&ip("10.0.0.5"), &None),
                access,
                "{allow:?} {default:?}"
            );
        }
    }

    /// Headers that a forwarder sends, but that name no user that the node
    /// takes.
    const HEADERS_NAMING_NO_USER: [&[&[u8]]; 8] = [
        &[b"0.0.0.0:80"],
        &[b"::ffff:0.0.0.0"],
        &[b"0.0.0.0"],
        &[b"::"],
        &[b"not-an-address"],
        &[b""],
        &[b"198.51.100.7, 127.0.0.2:8080x"],
        &[b"198.51.100.7", b"[::2"],
    ];

    /// Such a request has the forwarder as its client, and the rules decide
    /// for the forwarder as for any client.
    #[tokio::test]
    async fn a_forwarder_request_whose_header_names_no_user_has_the_forwarder_as_client() {
        for allow in [&["198.51.100.7"][..], &["198.51.100.7", "127.0.0.1"]] {
            for default in [DefaultAction::Limit, DefaultAction::Deny] {
                let manager = self::manager(add_forwarders(
                    &["127.0.0.1", "::1", "10.0.0.0/24"],
                    with_rules(allow, &[], default),
                ));
                let forwarder_allowed = allow.contains(&"127.0.0.1");
                let access = match (forwarder_allowed, default) {
                    (true, _) => ClientAccess::Allowed,
                    (false, DefaultAction::Limit) => ClientAccess::Limited,
                    (false, DefaultAction::Deny) => ClientAccess::Refused,
                };
                for values in HEADERS_NAMING_NO_USER {
                    assert_eq!(
                        manager.resolve_and_check(ip("127.0.0.1"), values),
                        (forwarder_as_client("127.0.0.1"), access),
                        "{allow:?} {default:?} {values:?}"
                    );
                }
                assert_eq!(naming_no_user(&manager).iter().sum::<u64>(), 8);
                assert_eq!(manager.metrics.unresolved_client_requests.get(), 0);
                assert_eq!(
                    manager.metrics.allow_rule_requests.get(),
                    if forwarder_allowed { 8 } else { 0 }
                );
                assert_eq!(manager.metrics.forwarded_requests_total(), 0);
                assert_eq!(
                    manager.metrics.requests_blocked_at_protocol.get(),
                    if access == ClientAccess::Refused {
                        8
                    } else {
                        0
                    }
                );
                // A user that the forwarder names is decided on its own.
                assert_eq!(
                    forwarded_request(&manager, "127.0.0.1", "198.51.100.7"),
                    ClientAccess::Allowed
                );
                assert_eq!(manager.metrics.forwarded_requests_total(), 1);
                // The header of a client that is no forwarder is ignored.
                let (client, _) = manager.resolve_and_check(ip("127.0.0.3"), &[b"0.0.0.0"]);
                assert_eq!(client, RequestClient::Direct("127.0.0.3".parse().unwrap()));
                assert_eq!(naming_no_user(&manager).iter().sum::<u64>(), 8);
            }
        }
    }

    /// Under dry run such a request has the forwarder as its client too, and
    /// the default action `deny` only counts it.
    #[tokio::test]
    async fn under_dry_run_a_forwarder_request_whose_header_names_no_user_has_the_forwarder_as_client()
     {
        let manager = manager(PolicyConfig {
            dry_run: true,
            ..add_forwarders(
                &["127.0.0.1", "::1", "10.0.0.0/24"],
                with_rules(&["198.51.100.7"], &[], DefaultAction::Deny),
            )
        });
        for values in HEADERS_NAMING_NO_USER {
            assert_eq!(
                manager.resolve_and_check(ip("127.0.0.1"), values),
                (forwarder_as_client("127.0.0.1"), ClientAccess::Allowed),
                "{values:?}"
            );
        }
        assert_eq!(naming_no_user(&manager).iter().sum::<u64>(), 8);
        assert_eq!(manager.metrics.requests_blocked_at_protocol.get(), 0);
        assert_eq!(manager.metrics.allow_rule_requests.get(), 0);
        assert_eq!(manager.metrics.num_dry_run_default_deny_requests.get(), 8);
    }

    /// A deny rule that decides for a forwarder refuses all its requests, also
    /// those with no usable header, and under both default actions. The deny
    /// rule of one forwarder does not reach another one.
    #[tokio::test]
    async fn a_deny_rule_of_a_forwarder_refuses_all_its_requests_and_no_other_forwarders() {
        for default in [DefaultAction::Limit, DefaultAction::Deny] {
            let manager = manager(add_forwarders(
                &["10.0.0.5", "10.0.0.6"],
                with_rules(&["198.51.100.7"], &["10.0.0.5"], default),
            ));
            assert_eq!(
                no_header_request(&manager, "10.0.0.5"),
                ClientAccess::Refused
            );
            assert_eq!(
                forwarded_request(&manager, "10.0.0.5", "198.51.100.7"),
                ClientAccess::Refused
            );
            let (client, access) = manager.resolve_and_check(ip("10.0.0.5"), &[b"not-an-address"]);
            assert_eq!(
                (client, access),
                (forwarder_as_client("10.0.0.5"), ClientAccess::Refused)
            );
            assert_eq!(manager.metrics.deny_rule_requests.get(), 3);
            assert_eq!(manager.metrics.default_deny_requests.get(), 0);
            // The other forwarder is not refused for it. With no header it is
            // its own client, which only the default action decides.
            let other = no_header_request(&manager, "10.0.0.6");
            assert_eq!(
                other,
                match default {
                    DefaultAction::Limit => ClientAccess::Limited,
                    DefaultAction::Deny => ClientAccess::Refused,
                }
            );
            assert_eq!(manager.metrics.deny_rule_requests.get(), 3);
            assert_eq!(manager.metrics.unresolved_client_requests.get(), 0);
        }
    }

    #[tokio::test]
    async fn a_broader_deny_rule_refuses_a_forwarder_and_an_allow_rule_restores_it() {
        let manager = manager(add_forwarders(
            &["10.0.0.5"],
            with_rules(&[], &["10.0.0.0/8"], DefaultAction::Limit),
        ));
        assert_eq!(
            no_header_request(&manager, "10.0.0.5"),
            ClientAccess::Refused
        );
        assert_eq!(
            forwarded_request(&manager, "10.0.0.5", "198.51.100.7"),
            ClientAccess::Refused
        );
        manager
            .add_rule(
                AccessRuleAction::Allow,
                parse_access_rule("10.0.0.5").unwrap(),
            )
            .unwrap();
        // The allow rule keeps the broader deny rule from stopping the
        // forwarder, and serves the request that takes the forwarder as the
        // client.
        assert_eq!(
            no_header_request(&manager, "10.0.0.5"),
            ClientAccess::Allowed
        );
        assert_eq!(manager.metrics.allow_rule_requests.get(), 1);
        assert_eq!(
            forwarded_request(&manager, "10.0.0.5", "198.51.100.7"),
            ClientAccess::Limited
        );
    }

    /// The rules and the default action decide for a user that a forwarder
    /// names as for a direct client.
    #[tokio::test]
    async fn a_forwarded_user_is_decided_as_a_direct_client() {
        for forwarder_allow_rule in [&[][..], &["10.0.0.5"][..]] {
            let allow = [forwarder_allow_rule, &["198.51.100.7"][..]].concat();
            let manager = manager(add_forwarders(
                &["10.0.0.5"],
                with_rules(&allow, &["198.51.100.8"], DefaultAction::Deny),
            ));
            for (user, access) in [
                ("198.51.100.7", ClientAccess::Allowed),
                ("198.51.100.8", ClientAccess::Refused),
                ("198.51.100.9", ClientAccess::Refused),
            ] {
                assert_eq!(
                    forwarded_request(&manager, "10.0.0.5", user),
                    access,
                    "{user}"
                );
                assert_eq!(manager.check(&ip(user), &None), access, "{user}");
            }
        }
    }

    #[tokio::test]
    async fn under_dry_run_the_requests_of_a_refused_forwarder_are_counted_and_served() {
        let dry_run = |policy_config: PolicyConfig| PolicyConfig {
            dry_run: true,
            ..policy_config
        };
        // No rule and no block: the default action decides for the client of
        // the request, which has none, and dry run only counts the refusal.
        let manager = manager(dry_run(add_forwarders(
            &["10.0.0.5"],
            with_rules(&[], &[], DefaultAction::Deny),
        )));
        assert_eq!(
            no_header_request(&manager, "10.0.0.5"),
            ClientAccess::Allowed
        );
        assert_eq!(manager.metrics.num_dry_run_default_deny_requests.get(), 1);

        let manager = self::manager(dry_run(add_forwarders(
            &["10.0.0.5"],
            with_rules(&[], &["10.0.0.5"], DefaultAction::Deny),
        )));
        assert_eq!(
            no_header_request(&manager, "10.0.0.5"),
            ClientAccess::Allowed
        );
        assert_eq!(
            forwarded_request(&manager, "10.0.0.5", "198.51.100.7"),
            ClientAccess::Allowed
        );
        assert_eq!(manager.metrics.num_dry_run_deny_rule_requests.get(), 2);
        assert_eq!(manager.metrics.num_dry_run_default_deny_requests.get(), 0);
        assert_eq!(manager.metrics.requests_blocked_at_protocol.get(), 0);
    }

    #[tokio::test]
    #[should_panic(expected = "access rule \"not-an-address\" in access-rules.forwarders")]
    async fn an_invalid_forwarder_stops_the_node() {
        manager(with_forwarders(&["not-an-address"]));
    }

    /// `max-hops` counts the forwarder that connects, so 0 stops the node.
    #[tokio::test]
    async fn a_max_hops_of_zero_stops_the_node() {
        let mut policy_config = with_forwarders(&["10.0.0.5"]);
        policy_config.access_rules.max_hops = 0;
        let panic = std::panic::catch_unwind(|| manager(policy_config))
            .err()
            .expect("max-hops 0 did not stop the node");
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(
            message.contains(
                "access-rules.max-hops must be at least 1: it counts the forwarder that connects"
            ),
            "{message}"
        );
        // Positive control: 1 and a larger value load.
        for max_hops in [1, 2, 100] {
            let mut policy_config = with_forwarders(&["10.0.0.5"]);
            policy_config.access_rules.max_hops = max_hops;
            assert_eq!(manager(policy_config).access_rules().max_hops, max_hops);
        }
    }

    /// `::ffff:0:0/96` is the IPv4-mapped form of `0.0.0.0/0`.
    #[tokio::test]
    async fn a_forwarder_that_matches_every_client_stops_the_node() {
        for rule in ["0.0.0.0/0", "::/0", "::ffff:0:0/96"] {
            let panic = std::panic::catch_unwind(|| manager(with_forwarders(&[rule])))
                .err()
                .unwrap_or_else(|| panic!("the forwarder {rule} did not stop the node"));
            let message = panic.downcast_ref::<String>().unwrap();
            assert!(
                message.contains(&format!(
                    "access rule \"{rule}\" in access-rules.forwarders: a network of prefix \
                     length 0 matches every client"
                )),
                "{message}"
            );
        }
        for rule in ["0.0.0.0/1", "::/1", "::ffff:0:0/97"] {
            manager(with_forwarders(&[rule]));
        }
    }

    /// The error names both readings of such a forwarder, and the node starts
    /// with each of them.
    #[tokio::test]
    async fn a_forwarder_with_host_bits_stops_the_node() {
        for (rule, error) in [
            (
                "10.0.0.5/24",
                "10.0.0.5/24 has host bits set: write 10.0.0.0/24 for the network, or 10.0.0.5 \
                 for the address",
            ),
            (
                "::ffff:10.0.0.5/120",
                "10.0.0.5/24 has host bits set: write 10.0.0.0/24 for the network, or 10.0.0.5 \
                 for the address",
            ),
            (
                "2001:db8::1/64",
                "2001:db8::1/64 has host bits set: write 2001:db8::/64 for the network, or \
                 2001:db8::1 for the address",
            ),
        ] {
            let panic = std::panic::catch_unwind(|| manager(with_forwarders(&[rule])))
                .err()
                .unwrap_or_else(|| panic!("the forwarder {rule} did not stop the node"));
            let message = panic.downcast_ref::<String>().unwrap();
            assert!(
                message.contains(&format!(
                    "access rule \"{rule}\" in access-rules.forwarders: {error}"
                )),
                "{message}"
            );
        }
        for rule in [
            "10.0.0.0/24",
            "10.0.0.5",
            "10.0.0.5/32",
            "::ffff:10.0.0.0/120",
            "2001:db8::/64",
            "2001:db8::1/128",
        ] {
            manager(with_forwarders(&[rule]));
        }
    }

    fn forwarder_with_header(network: &str, name: &str) -> Forwarder {
        Forwarder {
            network: network.to_string(),
            header: Some(ForwarderHeader {
                name: name.to_string(),
            }),
        }
    }

    /// An entry with no `header`, and one with `header: {}`, take the header
    /// `x-forwarded-for`. A name is held in lower case.
    #[test]
    fn a_forwarder_entry_takes_its_header_name_or_the_default() {
        let entries = parse_forwarders(&[
            Forwarder::new("10.0.0.5"),
            Forwarder {
                network: "10.0.1.0/24".to_string(),
                header: Some(ForwarderHeader::default()),
            },
            forwarder_with_header("10.0.2.0/24", "X-Iota-Client-IP"),
        ])
        .unwrap();
        let entries = entries
            .iter()
            .map(|entry| (entry.network.to_string(), entry.header_name.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            entries,
            [
                ("10.0.0.5/32".to_string(), "x-forwarded-for"),
                ("10.0.1.0/24".to_string(), "x-forwarded-for"),
                ("10.0.2.0/24".to_string(), "x-iota-client-ip"),
            ]
        );
    }

    /// The node reports a forwarder in its canonical form: a header with the
    /// default values is left out, and the name is in lower case.
    #[tokio::test]
    async fn the_access_rules_report_each_forwarder_in_its_canonical_form() {
        let mut policy_config = with_forwarders(&[]);
        policy_config.access_rules.forwarders = vec![
            Forwarder {
                network: "10.0.0.5".to_string(),
                header: Some(ForwarderHeader::default()),
            },
            forwarder_with_header("10.0.1.0/24", "X-Real-IP"),
        ];
        assert_eq!(
            manager(policy_config).access_rules().forwarders,
            [
                Forwarder::new("10.0.0.5/32"),
                forwarder_with_header("10.0.1.0/24", "x-real-ip"),
            ]
        );
    }

    #[test]
    fn a_forwarder_header_name_that_is_not_valid_stops_the_node() {
        for name in [
            "",
            "x forwarded",
            "x-real-ip\n",
            "x-real-ip-bin",
            "X-Real-IP-BIN",
        ] {
            let error =
                parse_forwarders(&[forwarder_with_header("10.0.0.5", name)]).expect_err(name);
            assert_eq!(
                error,
                format!(
                    "access rule \"10.0.0.5\" in access-rules.forwarders: the header name \
                     {name:?} is not a valid HTTP header name, or it ends in `-bin`, which gRPC \
                     reads as binary"
                )
            );
        }
        parse_forwarders(&[forwarder_with_header("10.0.0.5", "x-real-ip-bi")]).unwrap();
    }

    /// The header `forwarded` holds the format of RFC 7239, so the node can
    /// never take a client from it.
    #[test]
    fn a_forwarder_header_named_forwarded_stops_the_node() {
        for name in ["forwarded", "Forwarded"] {
            let error =
                parse_forwarders(&[forwarder_with_header("10.0.0.5", name)]).expect_err(name);
            assert_eq!(
                error,
                format!(
                    "access rule \"10.0.0.5\" in access-rules.forwarders: the header name \
                     {name:?} holds the format of RFC 7239 (`for=...`), from which the node \
                     cannot take a client"
                )
            );
        }
        parse_forwarders(&[forwarder_with_header("10.0.0.5", "x-forwarded")]).unwrap();
    }

    /// The node warns at startup about a deny rule that decides for a listed
    /// forwarder as a whole, as the node then refuses every request that
    /// passes through it.
    #[tokio::test]
    async fn a_deny_rule_that_decides_for_a_listed_forwarder_is_warned_about() {
        let warnings = |allow: &[&str], deny: &[&str]| {
            startup_warnings(add_forwarders(
                &["10.0.0.5", "10.0.1.0/24"],
                with_rules(allow, deny, DefaultAction::Limit),
            ))
            .into_iter()
            .filter(|line| line.contains("decides for the listed forwarder"))
            .map(|line| {
                line.split_once(" WARN ")
                    .map_or(line.clone(), |(_, text)| text.to_string())
            })
            .collect::<Vec<_>>()
        };
        let text = |rule: &str, forwarder: &str| {
            format!(
                "iota_traffic_controller::client_access: The deny rule {rule} decides for the \
                 listed forwarder {forwarder}: the node refuses every request that passes through \
                 it."
            )
        };
        assert_eq!(
            warnings(&[], &["10.0.0.0/16"]),
            [
                text("10.0.0.0/16", "10.0.0.5"),
                text("10.0.0.0/16", "10.0.1.0/24")
            ]
        );
        assert_eq!(
            warnings(&[], &["10.0.0.5"]),
            [text("10.0.0.5/32", "10.0.0.5")]
        );
        // An allow rule before the deny rule keeps the forwarder served.
        assert_eq!(
            warnings(&["10.0.0.5"], &["10.0.0.0/16"]),
            [text("10.0.0.0/16", "10.0.1.0/24")]
        );
        // A deny rule that holds no forwarder, and one that holds part of a
        // network of a forwarder, give no warning.
        assert!(warnings(&[], &["198.51.100.0/24", "10.0.1.0/25"]).is_empty());
    }

    /// Two forwarders that share an address stop the node, whichever holds the
    /// other, in whichever form they are written. Adjacent networks load.
    #[test]
    fn two_forwarders_that_share_an_address_stop_the_node() {
        for (first, second, shared) in [
            ("10.0.0.5", "10.0.0.5", "10.0.0.5/32"),
            ("10.0.0.0/24", "10.0.0.5", "10.0.0.5/32"),
            ("10.0.0.5", "10.0.0.0/24", "10.0.0.0/24"),
            ("10.0.0.0/24", "::ffff:10.0.0.0/120", "10.0.0.0/24"),
            ("2001:db8::/64", "2001:db8::1", "2001:db8::1/128"),
        ] {
            let error = parse_forwarders(&[
                Forwarder::new(first),
                forwarder_with_header(second, "x-real-ip"),
            ])
            .expect_err(first);
            assert!(
                error.starts_with("access-rules.forwarders holds ")
                    && error.ends_with("which share an address. List each address once")
                    && error.contains(shared),
                "{first} {second}: {error}"
            );
        }
        parse_forwarders(&[
            Forwarder::new("10.0.0.0/25"),
            Forwarder::new("10.0.0.128/25"),
            Forwarder::new("10.0.1.0/24"),
            Forwarder::new("2001:db8::/64"),
            Forwarder::new("2001:db8:0:1::/64"),
        ])
        .unwrap();
    }

    #[tokio::test]
    async fn a_rule_changed_at_runtime_applies_to_the_next_check() {
        let manager = manager(base_policy_config(false, 120));
        let rule = parse_access_rule("10.0.0.0/24").unwrap();
        assert_eq!(
            manager.added_at(AccessRuleAction::Deny, rule),
            Ok(AccessRuleAdded::AtEnd)
        );
        assert_eq!(
            manager.added_at(AccessRuleAction::Deny, rule),
            Ok(AccessRuleAdded::AlreadyHeld)
        );
        assert_eq!(manager.check(&Some(CLIENT), &None), ClientAccess::Refused);

        assert_eq!(
            manager.added_at(
                AccessRuleAction::Allow,
                parse_access_rule("10.0.0.1").unwrap()
            ),
            Ok(AccessRuleAdded::Before(AccessRule {
                action: AccessRuleAction::Deny,
                network: "10.0.0.0/24".to_string(),
            }))
        );
        assert_eq!(manager.check(&Some(CLIENT), &None), ClientAccess::Allowed);

        assert!(manager.remove_rule(AccessRuleAction::Deny, rule).outcome);
        assert!(!manager.remove_rule(AccessRuleAction::Deny, rule).outcome);
        assert_eq!(manager.check(&ip("10.0.0.2"), &None), ClientAccess::Limited);
    }

    /// The rules in force, as `action network` in their order.
    fn held_rules(manager: &ClientAccessManager) -> Vec<String> {
        manager
            .rules
            .load()
            .rules
            .iter()
            .map(Rule::to_string)
            .collect()
    }

    /// The rules after one add, with the result of the add, and the effects
    /// that every add must keep: a valid order.
    fn rules_after_add(
        start: &[(AccessRuleAction, &str)],
        action: AccessRuleAction,
        network: &str,
    ) -> (Result<AccessRuleAdded, String>, Vec<String>) {
        let manager = manager(with_ordered_rules(start, DefaultAction::Limit));
        let result = manager.added_at(action, parse_access_rule(network).unwrap());
        assert_eq!(manager.rules.load().check_order(), Ok(()), "{network}");
        let held = held_rules(&manager);
        (result, held)
    }

    /// A new rule goes directly before the first rule that holds it, or at
    /// the end, so that the list stays valid and no add needs a position.
    #[tokio::test]
    async fn a_new_rule_goes_before_the_first_rule_that_holds_it_or_at_the_end() {
        use AccessRuleAction::{Allow, Deny};
        let before = |action: &str, network: &str| {
            AccessRuleAdded::Before(AccessRule {
                action: if action == "allow" { Allow } else { Deny },
                network: network.to_string(),
            })
        };
        for (start, action, network, expected, place) in [
            (
                vec![(Allow, "10.0.0.0/8")],
                Deny,
                "10.1.0.0/16",
                vec!["deny 10.1.0.0/16", "allow 10.0.0.0/8"],
                before("allow", "10.0.0.0/8"),
            ),
            (
                vec![
                    (Deny, "10.1.2.0/24"),
                    (Allow, "10.0.0.0/8"),
                    (Deny, "0.0.0.0/0"),
                ],
                Allow,
                "10.1.0.0/16",
                vec![
                    "deny 10.1.2.0/24",
                    "allow 10.1.0.0/16",
                    "allow 10.0.0.0/8",
                    "deny 0.0.0.0/0",
                ],
                before("allow", "10.0.0.0/8"),
            ),
            (
                vec![(Allow, "10.0.0.0/8")],
                Deny,
                "192.0.2.0/24",
                vec!["allow 10.0.0.0/8", "deny 192.0.2.0/24"],
                AccessRuleAdded::AtEnd,
            ),
            (
                vec![(Allow, "10.1.0.0/16")],
                Deny,
                "10.0.0.0/8",
                vec!["allow 10.1.0.0/16", "deny 10.0.0.0/8"],
                AccessRuleAdded::AtEnd,
            ),
            (
                vec![(Allow, "::/0")],
                Deny,
                "10.0.0.1",
                vec!["allow ::/0", "deny 10.0.0.1/32"],
                AccessRuleAdded::AtEnd,
            ),
            (
                vec![(Allow, "0.0.0.0/0")],
                Deny,
                "2001:db8::/32",
                vec!["allow 0.0.0.0/0", "deny 2001:db8::/32"],
                AccessRuleAdded::AtEnd,
            ),
            (
                vec![(Allow, "10.0.0.0/25"), (Allow, "10.0.0.128/25")],
                Deny,
                "10.0.0.0/24",
                vec![
                    "allow 10.0.0.0/25",
                    "allow 10.0.0.128/25",
                    "deny 10.0.0.0/24",
                ],
                AccessRuleAdded::AtEnd,
            ),
            (
                vec![(Deny, "2001:db8::/32")],
                Allow,
                "2001:db8:1:2::5/128",
                vec!["allow 2001:db8:1:2::5/128", "deny 2001:db8::/32"],
                before("deny", "2001:db8::/32"),
            ),
        ] {
            let (result, held) = rules_after_add(&start, action, network);
            assert_eq!(result, Ok(place), "{action} {network}");
            assert_eq!(held, expected, "{action} {network}");
        }
    }

    #[tokio::test]
    async fn adding_a_rule_that_the_rules_hold_changes_nothing() {
        use AccessRuleAction::{Allow, Deny};
        let start = [(Deny, "198.51.100.7"), (Allow, "198.51.100.0/24")];
        for network in ["198.51.100.7", "::ffff:198.51.100.7/128"] {
            let (result, held) = rules_after_add(&start, Deny, network);
            assert_eq!(result, Ok(AccessRuleAdded::AlreadyHeld), "{network}");
            assert_eq!(held, ["deny 198.51.100.7/32", "allow 198.51.100.0/24"]);
        }
    }

    #[tokio::test]
    async fn adding_the_same_network_with_the_other_action_is_rejected() {
        use AccessRuleAction::{Allow, Deny};
        let start = [(Deny, "198.51.100.7"), (Allow, "198.51.100.0/24")];
        for (action, network, error) in [
            (
                Deny,
                "198.51.100.0/24",
                "Cannot add deny 198.51.100.0/24: the rules hold allow 198.51.100.0/24. Remove it \
                 first.",
            ),
            (
                Deny,
                "::ffff:198.51.100.0/120",
                "Cannot add deny 198.51.100.0/24: the rules hold allow 198.51.100.0/24. Remove it \
                 first.",
            ),
            (
                Allow,
                "198.51.100.7",
                "Cannot add allow 198.51.100.7/32: the rules hold deny 198.51.100.7/32. Remove it \
                 first.",
            ),
        ] {
            let (result, held) = rules_after_add(&start, action, network);
            assert_eq!(result, Err(error.to_string()), "{action} {network}");
            assert_eq!(held, ["deny 198.51.100.7/32", "allow 198.51.100.0/24"]);
        }
    }

    #[tokio::test]
    async fn removing_a_rule_keeps_the_order_of_the_others() {
        use AccessRuleAction::{Allow, Deny};
        let manager = manager(with_ordered_rules(
            &[
                (Deny, "10.1.2.0/24"),
                (Allow, "10.1.0.0/16"),
                (Deny, "10.0.0.0/8"),
            ],
            DefaultAction::Limit,
        ));
        let remove = |action, network| {
            manager
                .remove_rule(action, parse_access_rule(network).unwrap())
                .outcome
        };
        // The same network with the other action is another rule.
        assert!(!remove(Allow, "10.0.0.0/8"));
        assert_eq!(held_rules(&manager).len(), 3);
        assert!(remove(Allow, "::ffff:10.1.0.0/112"));
        assert_eq!(
            held_rules(&manager),
            ["deny 10.1.2.0/24", "deny 10.0.0.0/8"]
        );
        assert_eq!(manager.rules.load().check_order(), Ok(()));
    }

    /// Rule changes at the same time each keep the rule they add, so that the
    /// rule is in force when the change says it was added.
    #[tokio::test]
    async fn concurrent_rule_changes_keep_every_rule() {
        const THREADS: u8 = 4;
        const RULES_PER_THREAD: u8 = 200;
        let manager = manager(base_policy_config(false, 120));
        let start = std::sync::Barrier::new(THREADS.into());
        let address = |thread, rule| IpAddr::V4(Ipv4Addr::new(10, 1, thread, rule));
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (manager, start) = (&manager, &start);
                scope.spawn(move || {
                    start.wait();
                    for rule in 0..RULES_PER_THREAD {
                        let rule = IpNet::from(address(thread, rule));
                        assert_eq!(
                            manager.added_at(AccessRuleAction::Allow, rule),
                            Ok(AccessRuleAdded::AtEnd)
                        );
                    }
                });
            }
        });

        let total = usize::from(THREADS) * usize::from(RULES_PER_THREAD);
        assert_eq!(manager.rules.load().rules.len(), total);
        for thread in 0..THREADS {
            for rule in 0..RULES_PER_THREAD {
                let client = address(thread, rule);
                assert_eq!(
                    manager.check(&Some(client), &None),
                    ClientAccess::Allowed,
                    "{client}"
                );
            }
        }
    }

    fn change_with_notes<T>(outcome: T, notes: &[&str]) -> TrafficControlChange<T> {
        TrafficControlChange {
            outcome,
            notes: notes.iter().map(|note| note.to_string()).collect(),
        }
    }

    const NO_ALLOW_RULE_LEFT: &str = "No allow rule is left, and the default action is deny. \
                                      Outside dry run, the node refuses every client.";

    /// A removal of the last allow rule under the default action `deny`
    /// notes that the node now refuses every client.
    #[tokio::test]
    async fn removing_the_last_allow_rule_under_the_default_deny_is_noted() {
        let rule = |rule| parse_access_rule(rule).unwrap();
        let two_allow_rules = manager(with_rules(
            &["10.0.0.1", "10.0.0.2"],
            &[],
            DefaultAction::Deny,
        ));
        assert_eq!(
            two_allow_rules.remove_rule(AccessRuleAction::Allow, rule("10.0.0.1")),
            change_with_notes(true, &[])
        );
        assert_eq!(
            two_allow_rules.remove_rule(AccessRuleAction::Allow, rule("10.0.0.2")),
            change_with_notes(true, &[NO_ALLOW_RULE_LEFT])
        );
        // Nothing changed, so there is nothing to note.
        assert_eq!(
            two_allow_rules.remove_rule(AccessRuleAction::Allow, rule("10.0.0.2")),
            change_with_notes(false, &[])
        );

        // Under the default action `limit` the node still serves the clients.
        let default_limit = manager(with_rules(&["10.0.0.1"], &[], DefaultAction::Limit));
        assert_eq!(
            default_limit.remove_rule(AccessRuleAction::Allow, rule("10.0.0.1")),
            change_with_notes(true, &[])
        );

        // The default action applies to the listed forwarders and the users
        // that they name too, so the note is the same.
        let with_a_forwarder = manager(add_forwarders(
            &["10.0.0.5"],
            with_rules(&["10.0.0.1"], &[], DefaultAction::Deny),
        ));
        assert_eq!(
            with_a_forwarder.remove_rule(AccessRuleAction::Allow, rule("10.0.0.1")),
            change_with_notes(
                true,
                &[
                    "No allow rule is left, and the default action is deny. Outside dry run, the \
                   node refuses every client."
                ]
            )
        );
    }

    /// An unblock of a client that a deny rule still refuses names the
    /// longest deny rule that holds the whole client.
    #[tokio::test]
    async fn an_unblock_of_a_client_that_a_deny_rule_refuses_names_the_rule() {
        let manager = manager(with_rules(
            &["192.0.2.9"],
            &[
                "192.0.2.0/24",
                "192.0.2.0/28",
                "2001:db8::/32",
                "2001:db9:1:2::5",
            ],
            DefaultAction::Limit,
        ));
        let ipv6_client = client_prefix(v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 1]), 64);
        manager.block_client(ipv6_client, BlockReason::Spam);
        for (client, unblocked, notes) in [
            (
                ip("192.0.2.7"),
                false,
                &["The deny rule 192.0.2.0/28 still refuses 192.0.2.7 outside dry run."][..],
            ),
            (
                ip("192.0.2.77"),
                false,
                &["The deny rule 192.0.2.0/24 still refuses 192.0.2.77 outside dry run."][..],
            ),
            (
                Some(ipv6_client),
                true,
                &["The deny rule 2001:db8::/32 still refuses 2001:db8:1:2::/64 outside dry run."][..],
            ),
            // The deny rule holds the address as the operator wrote it, not
            // its whole IPv6 prefix.
            (
                ip("2001:db9:1:2::5"),
                false,
                &[
                    "The deny rule 2001:db9:1:2::5/128 still refuses 2001:db9:1:2::5 outside dry \
                   run.",
                ][..],
            ),
            // An allow rule decides for the client.
            (ip("192.0.2.9"), false, &[][..]),
            // No rule decides for the client.
            (ip("203.0.113.9"), false, &[][..]),
        ] {
            let client = client.unwrap();
            assert_eq!(
                manager.unblock(IpNet::from(client)),
                change_with_notes(unblocked, notes),
                "{client}"
            );
        }
    }

    /// A deny rule added over longer allow rules notes them: they still decide
    /// for their addresses. Above five of them, it gives their number.
    #[tokio::test]
    async fn an_added_deny_rule_notes_the_longer_allow_rules_inside_it() {
        let rule = |rule| parse_access_rule(rule).unwrap();
        let manager = manager(with_rules(
            &[
                "10.0.0.0/8",
                "10.1.0.1",
                "10.2.0.0/16",
                "10.3.0.0/16",
                "192.0.2.1",
            ],
            &[],
            DefaultAction::Limit,
        ));
        for (deny_rule, added, notes) in [
            (
                "10.1.0.0/16",
                true,
                &["The allow rule 10.1.0.1/32 inside 10.1.0.0/16 still serves its addresses."][..],
            ),
            (
                "10.0.0.0/7",
                true,
                &[
                    "The allow rules 10.1.0.1/32, 10.2.0.0/16, 10.3.0.0/16 and 10.0.0.0/8 inside \
                   10.0.0.0/7 still serve their addresses.",
                ][..],
            ),
            ("10.0.0.0/7", false, &[][..]),
            ("198.51.100.0/24", true, &[][..]),
        ] {
            assert_eq!(
                manager
                    .add_rule(AccessRuleAction::Deny, rule(deny_rule))
                    .map(|change| (change.outcome != AccessRuleAdded::AlreadyHeld, change.notes)),
                Ok((added, change_with_notes((), notes).notes)),
                "{deny_rule}"
            );
        }

        for allow_rule in ["10.4.0.1", "10.5.0.1"] {
            manager
                .add_rule(AccessRuleAction::Allow, rule(allow_rule))
                .unwrap();
        }
        assert_eq!(
            manager
                .add_rule(AccessRuleAction::Deny, rule("0.0.0.0/0"))
                .map(|change| change.notes),
            Ok(vec![
                "7 allow rules inside 0.0.0.0/0 still serve their addresses.".to_string()
            ])
        );
    }

    /// A blocklist key that a forwarder matches an address of may get no
    /// block line, whether the forwarder is an address or a network, inside
    /// the key or around it, and in whichever form it is written. A forwarder
    /// is no allow rule, so it never keeps the key from a block.
    #[tokio::test]
    async fn a_key_that_holds_a_forwarder_may_get_no_block_line() {
        let manager = manager(with_forwarders(&[
            "10.0.0.5",
            "10.0.1.0/24",
            "::ffff:192.0.2.0/120",
            "2001:db8:1:2::5",
            "2001:db8:5::/48",
        ]));
        let rules = manager.rules.load();
        for (key, may_log) in [
            ("10.0.0.5", false),
            ("10.0.0.6", true),
            ("10.0.1.7", false),
            ("192.0.2.9", false),
            ("2001:db8:1:2::", false),
            ("2001:db8:1:3::", true),
            ("2001:db8:5:1::", false),
        ] {
            let key = key.parse().unwrap();
            assert_eq!(
                manager.blocklist.may_log_block_line(&rules, key),
                may_log,
                "{key}"
            );
            assert!(
                !manager.blocklist.allow_rule_decides_for(&rules, key),
                "{key}"
            );
        }
    }

    /// An added IPv6 allow rule longer than the prefix that the policies
    /// count as one client notes that a firewall that acts on the block line of
    /// that prefix also cuts off the addresses of the rule.
    #[tokio::test]
    async fn an_added_ipv6_allow_rule_longer_than_the_client_prefix_is_noted() {
        let rule = |rule| parse_access_rule(rule).unwrap();
        for (ipv6_prefix_len, allow_rule, notes) in [
            (
                64,
                "2001:db8:1:2::7",
                &[
                    "The policies count each IPv6 /64 prefix as one client. A block of \
                     2001:db8:1:2::/64 logs a block line for the whole prefix, so a firewall that \
                     acts on the line also cuts off the addresses of this rule. The node itself \
                     still serves them.",
                ][..],
            ),
            (
                56,
                "2001:db8:1:20::/60",
                &[
                    "The policies count each IPv6 /56 prefix as one client. A block of \
                     2001:db8:1::/56 logs a block line for the whole prefix, so a firewall that \
                     acts on the line also cuts off the addresses of this rule. The node itself \
                     still serves them.",
                ][..],
            ),
            (64, "2001:db8:1:2::/64", &[][..]),
            (64, "2001:db8::/48", &[][..]),
            // The policies count each address of this range as a client.
            (64, "2001:0:1:2::7", &[][..]),
            (64, "10.0.0.1", &[][..]),
        ] {
            let manager = manager(PolicyConfig {
                ipv6_prefix_len,
                ..base_policy_config(false, 120)
            });
            assert_eq!(
                manager
                    .add_rule(AccessRuleAction::Allow, rule(allow_rule))
                    .map(|change| (change.outcome != AccessRuleAdded::AlreadyHeld, change.notes)),
                Ok((true, change_with_notes((), notes).notes)),
                "{allow_rule}"
            );
        }
    }

    /// What the note on a long IPv6 allow rule says: a breach of another
    /// address of the prefix that holds the rule blocks the whole prefix and
    /// logs its block line, while the node still serves the address of the
    /// rule.
    #[tokio::test]
    async fn a_breach_in_the_prefix_of_a_long_ipv6_allow_rule_blocks_and_logs_the_whole_prefix() {
        let manager = manager(with_rules(&["2001:db8:1:2::7"], &[], DefaultAction::Limit));
        let neighbour = v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 5]);
        let log = capture_plain(|| manager.block_client(neighbour, BlockReason::Spam));
        let [blocked] = manager.blocklist(10).clients.try_into().unwrap();
        assert_eq!(blocked.client, "2001:db8:1:2::/64");
        let [line] = log.block_lines().try_into().unwrap();
        assert!(
            line.ends_with("client_blocked client=2001:db8:1:2::/64 reason=spam ttl_secs=120"),
            "{line}"
        );
        assert_eq!(
            manager.check(&Some(neighbour), &None),
            ClientAccess::Refused
        );
        assert_eq!(
            manager.check(&ip("2001:db8:1:2::7"), &None),
            ClientAccess::Allowed
        );
    }

    #[test]
    fn rules_are_made_canonical() {
        let parse = |rule| parse_access_rule(rule).unwrap().to_string();
        assert_eq!(parse("203.0.113.7"), "203.0.113.7/32");
        assert_eq!(parse("::ffff:10.0.0.0/104"), "10.0.0.0/8");
        assert_eq!(parse("::ffff:10.0.0.1"), "10.0.0.1/32");
        assert_eq!(parse("2001:db8::1"), "2001:db8::1/128");
        assert_eq!(parse("::ffff:0.0.0.0/96"), "0.0.0.0/0");
        assert_eq!(parse("::fffe:0:0/95"), "::fffe:0:0/95");
        assert!(
            parse_access_rule("10.0.0.1/33")
                .unwrap_err()
                .starts_with("not a CIDR network: the address or the prefix length")
        );
        assert!(parse_access_rule("not-an-address").is_err());
    }

    /// A network with host bits set can mean the network or the address, so
    /// the node takes neither. An IPv4-mapped rule is checked in its IPv4
    /// form.
    #[test]
    fn a_network_with_host_bits_is_rejected_with_both_readings() {
        for (rule, error) in [
            (
                "203.0.113.7/16",
                "203.0.113.7/16 has host bits set: write 203.0.0.0/16 for the network, or \
                 203.0.113.7 for the address",
            ),
            (
                "2001:db8::1/64",
                "2001:db8::1/64 has host bits set: write 2001:db8::/64 for the network, or \
                 2001:db8::1 for the address",
            ),
            (
                "::ffff:203.0.113.7/112",
                "203.0.113.7/16 has host bits set: write 203.0.0.0/16 for the network, or \
                 203.0.113.7 for the address",
            ),
        ] {
            assert_eq!(parse_access_rule(rule), Err(error.to_string()), "{rule}");
        }
        for (rule, canonical) in [
            ("203.0.0.0/16", "203.0.0.0/16"),
            ("203.0.113.7/32", "203.0.113.7/32"),
            ("2001:db8::/64", "2001:db8::/64"),
            ("::ffff:203.0.0.0/112", "203.0.0.0/16"),
        ] {
            assert_eq!(
                parse_access_rule(rule).map(|rule| rule.to_string()),
                Ok(canonical.to_string()),
                "{rule}"
            );
        }
    }

    #[tokio::test]
    #[should_panic(
        expected = "Invalid traffic control config: access rule \"203.0.113.7/16\" in \
                    access-rules.rules: 203.0.113.7/16 has host bits set: write 203.0.0.0/16 for \
                    the network, or 203.0.113.7 for the address"
    )]
    async fn a_rule_with_host_bits_stops_the_node() {
        manager(with_rules(&[], &["203.0.113.7/16"], DefaultAction::Limit));
    }

    /// Some tools read a leading zero in an IPv4 part as octal, so `010.0.0.0/8`
    /// can mean another network than `10.0.0.0/8`. The node takes neither.
    #[test]
    fn a_leading_zero_in_an_ipv4_part_is_rejected() {
        for rule in [
            "010.0.0.0/8",
            "010.0.0.1",
            "10.00.0.1",
            "10.0.0.01/32",
            "::ffff:010.0.0.1",
            "::ffff:010.0.0.0/104",
        ] {
            assert_eq!(
                parse_access_rule(rule),
                Err(format!(
                    "{rule} has a leading zero in an IPv4 part, which some tools read as octal: \
                     write the part with no leading zero"
                )),
                "{rule}"
            );
        }
        for (rule, canonical) in [
            ("10.0.0.0/8", "10.0.0.0/8"),
            ("0.0.0.0/0", "0.0.0.0/0"),
            ("10.0.0.1", "10.0.0.1/32"),
            ("::ffff:10.0.0.1", "10.0.0.1/32"),
        ] {
            assert_eq!(
                parse_access_rule(rule).map(|rule| rule.to_string()),
                Ok(canonical.to_string()),
                "{rule}"
            );
        }
    }

    #[tokio::test]
    #[should_panic(
        expected = "Invalid traffic control config: access rule \"010.0.0.0/8\" in \
                    access-rules.rules: 010.0.0.0/8 has a leading zero in an IPv4 part, which \
                    some tools read as octal: write the part with no leading zero"
    )]
    async fn a_rule_with_a_leading_zero_stops_the_node() {
        manager(with_rules(&[], &["010.0.0.0/8"], DefaultAction::Limit));
    }

    #[tokio::test]
    #[should_panic(
        expected = "Invalid traffic control config: access rule \"10.0.0.300\" in \
                    access-rules.rules: not an IP address or a CIDR network"
    )]
    async fn an_invalid_rule_stops_the_node() {
        manager(with_rules(&["10.0.0.300"], &[], DefaultAction::Limit));
    }

    #[tokio::test]
    #[should_panic(
        expected = "Invalid traffic control config: access-rules.rules holds 10.0.0.1/32 twice: \
                    allow 10.0.0.1/32 and deny 10.0.0.1/32. Remove one of them"
    )]
    async fn the_same_network_twice_stops_the_node() {
        manager(with_ordered_rules(
            &[
                (AccessRuleAction::Allow, "10.0.0.1"),
                (AccessRuleAction::Deny, "::ffff:10.0.0.1"),
            ],
            DefaultAction::Limit,
        ));
    }

    #[tokio::test]
    #[should_panic(
        expected = "Invalid traffic control config: the rule allow 10.1.0.0/16 in \
                    access-rules.rules can never match: the rule deny 10.0.0.0/8 before it holds \
                    all of its addresses. Move it before deny 10.0.0.0/8 so that it decides for \
                    its addresses, or remove it"
    )]
    async fn a_rule_that_a_rule_before_it_holds_stops_the_node() {
        manager(with_ordered_rules(
            &[
                (AccessRuleAction::Deny, "10.0.0.0/8"),
                (AccessRuleAction::Allow, "10.1.0.0/16"),
            ],
            DefaultAction::Limit,
        ));
    }

    #[test]
    fn an_ipv6_client_is_its_address_prefix() {
        let client = v6([0x2001, 0xdb8, 1, 2, 3, 4, 5, 6]);
        assert_eq!(
            client_prefix(client, 64),
            v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 0])
        );
        assert_eq!(
            client_prefix(client, 48),
            v6([0x2001, 0xdb8, 1, 0, 0, 0, 0, 0])
        );
        assert_eq!(client_prefix(client, 128), client);
    }

    #[test]
    fn an_ipv4_client_is_its_full_address() {
        assert_eq!(client_prefix(CLIENT, 64), CLIENT);
        let IpAddr::V4(address) = CLIENT else {
            unreachable!()
        };
        let mapped = IpAddr::V6(address.to_ipv6_mapped());
        assert_eq!(client_prefix(mapped, 64), CLIENT);
    }

    #[test]
    fn ipv6_addresses_whose_leading_bits_are_shared_are_kept_whole() {
        for client in [
            v6([0, 0, 0, 0, 0, 0, 0, 1]),
            v6([0, 0, 0, 0, 0, 0, 0x0a00, 0x0001]),
            v6([0xfe80, 0, 0, 0, 1, 2, 3, 4]),
            v6([0x2001, 0, 0x4136, 0xe378, 0x8000, 0x63bf, 0x3fff, 0xfdd2]),
            v6([0x64, 0xff9b, 0, 0, 0, 0, 0x0a00, 0x0001]),
            v6([0x64, 0xff9b, 1, 0x0a00, 0x0001, 0, 0, 0]),
        ] {
            assert_eq!(client_prefix(client, 64), client);
        }
    }

    #[test]
    fn a_cut_address_keeps_the_prefix_length_of_its_address() {
        // The block log line works the prefix length out again from the
        // blocklist key, so cutting must not move an address into or out of
        // a range kept whole.
        for client in [
            v6([0x2001, 0xdb8, 1, 2, 3, 4, 5, 6]),
            v6([0x2001, 1, 2, 3, 4, 5, 6, 7]),
            v6([0xfec0, 0, 0, 0, 0, 0, 0, 1]),
            v6([0x64, 0xff9a, 1, 2, 3, 4, 5, 6]),
            v6([0, 1, 2, 3, 4, 5, 6, 7]),
            v6([0, 0, 0, 0, 0xffff, 0, 0x0a00, 1]),
            v6([0xfe80, 0, 0, 0, 1, 2, 3, 4]),
        ] {
            let IpAddr::V6(address) = client else {
                unreachable!()
            };
            for ipv6_prefix_len in MIN_IPV6_PREFIX_LEN..=128 {
                let IpAddr::V6(key) = client_prefix(client, ipv6_prefix_len) else {
                    unreachable!()
                };
                assert_eq!(
                    ipv6_prefix_len_of(key, ipv6_prefix_len),
                    ipv6_prefix_len_of(address, ipv6_prefix_len),
                    "{client} at /{ipv6_prefix_len}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_block_covers_the_ipv6_prefix_of_the_client() {
        let manager = manager(base_policy_config(false, 120));
        manager.block_client(
            client_prefix(v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 1]), 64),
            BlockReason::Spam,
        );
        assert!(
            !manager
                .check(&Some(v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 0xffff])), &None)
                .is_served()
        );
        assert!(
            manager
                .check(&Some(v6([0x2001, 0xdb8, 1, 3, 0, 0, 0, 1])), &None)
                .is_served()
        );
    }

    #[tokio::test]
    async fn a_prefix_length_of_128_blocks_only_the_address() {
        let manager = manager(PolicyConfig {
            ipv6_prefix_len: 128,
            ..base_policy_config(false, 120)
        });
        let client = v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 1]);
        manager.block_client(client, BlockReason::Spam);
        assert!(!manager.check(&Some(client), &None).is_served());
        assert!(
            manager
                .check(&Some(v6([0x2001, 0xdb8, 1, 2, 0, 0, 0, 2])), &None)
                .is_served()
        );
    }

    #[tokio::test]
    #[should_panic(expected = "the IPv6 prefix length 31 is not between 32 and 128")]
    async fn a_prefix_length_below_32_is_rejected() {
        manager(PolicyConfig {
            ipv6_prefix_len: 31,
            ..base_policy_config(false, 120)
        });
    }

    #[tokio::test]
    #[should_panic(expected = "the IPv6 prefix length 129 is not between 32 and 128")]
    async fn a_prefix_length_above_128_is_rejected() {
        manager(PolicyConfig {
            ipv6_prefix_len: 129,
            ..base_policy_config(false, 120)
        });
    }

    /// The rules `rules`, parsed as the node parses them, with no check.
    fn rule_set(rules: &[(AccessRuleAction, &str)]) -> RuleSet {
        RuleSet {
            rules: rules
                .iter()
                .map(|(action, network)| Rule {
                    action: *action,
                    network: parse_access_rule(network).unwrap(),
                })
                .collect(),
            default: DefaultAction::Limit,
            forwarders: vec![],
            max_hops: 1,
            dry_run: false,
        }
    }

    /// What the check of the list at startup says about each list: the full
    /// text of the first problem, or that the list loads.
    #[test]
    fn the_check_of_the_list_names_the_first_rule_that_can_never_match() {
        use AccessRuleAction::{Allow, Deny};
        let twice = |network: &str, first: &str, second: &str| {
            Err(format!(
                "Invalid traffic control config: access-rules.rules holds {network} twice: \
                 {first} and {second}. Remove one of them"
            ))
        };
        let never = |rule: &str, holder: &str| {
            Err(format!(
                "Invalid traffic control config: the rule {rule} in access-rules.rules can never \
                 match: the rule {holder} before it holds all of its addresses. Move it before \
                 {holder} so that it decides for its addresses, or remove it"
            ))
        };
        type Rules<'a> = Vec<(AccessRuleAction, &'a str)>;
        let table: Vec<(Rules, Result<(), String>)> = vec![
            // The same network twice, with the same and the other action, in
            // each way to write it.
            (
                vec![(Allow, "10.0.0.1"), (Allow, "10.0.0.1/32")],
                twice("10.0.0.1/32", "allow 10.0.0.1/32", "allow 10.0.0.1/32"),
            ),
            (
                vec![(Allow, "192.0.2.0/24"), (Deny, "::ffff:192.0.2.0/120")],
                twice("192.0.2.0/24", "allow 192.0.2.0/24", "deny 192.0.2.0/24"),
            ),
            (
                vec![
                    (Deny, "10.0.0.1"),
                    (Allow, "192.0.2.1"),
                    (Allow, "::ffff:10.0.0.1"),
                ],
                twice("10.0.0.1/32", "deny 10.0.0.1/32", "allow 10.0.0.1/32"),
            ),
            (
                vec![(Deny, "2001:db8::/32"), (Allow, "2001:db8:0::/32")],
                twice("2001:db8::/32", "deny 2001:db8::/32", "allow 2001:db8::/32"),
            ),
            // A rule that a rule before it holds, right before it and not.
            (
                vec![(Deny, "10.0.0.0/8"), (Allow, "10.1.0.0/16")],
                never("allow 10.1.0.0/16", "deny 10.0.0.0/8"),
            ),
            (
                vec![
                    (Deny, "10.0.0.0/8"),
                    (Allow, "192.0.2.0/24"),
                    (Allow, "10.1.0.0/16"),
                ],
                never("allow 10.1.0.0/16", "deny 10.0.0.0/8"),
            ),
            (
                vec![(Allow, "198.51.100.0/24"), (Deny, "198.51.100.7")],
                never("deny 198.51.100.7/32", "allow 198.51.100.0/24"),
            ),
            (
                vec![
                    (Deny, "10.0.0.0/16"),
                    (Allow, "10.0.0.0/8"),
                    (Allow, "10.0.1.0/24"),
                ],
                never("allow 10.0.1.0/24", "deny 10.0.0.0/16"),
            ),
            // An IPv4-mapped rule of /96 or longer is the IPv4 rule.
            (
                vec![(Deny, "::ffff:0.0.0.0/96"), (Allow, "10.0.0.1")],
                never("allow 10.0.0.1/32", "deny 0.0.0.0/0"),
            ),
            // /0 holds every rule of its family and no rule of the other.
            (
                vec![(Deny, "0.0.0.0/0"), (Allow, "192.0.2.0/24")],
                never("allow 192.0.2.0/24", "deny 0.0.0.0/0"),
            ),
            (
                vec![(Deny, "::/0"), (Allow, "2001:db8::/32")],
                never("allow 2001:db8::/32", "deny ::/0"),
            ),
            (vec![(Deny, "0.0.0.0/0"), (Allow, "2001:db8::/32")], Ok(())),
            (vec![(Deny, "::/0"), (Allow, "10.0.0.0/8")], Ok(())),
            (vec![(Deny, "::/0"), (Allow, "0.0.0.0/0")], Ok(())),
            // A rule that is the same network and is held too: the same
            // network is reported.
            (
                vec![
                    (Deny, "10.1.0.0/16"),
                    (Allow, "10.0.0.0/8"),
                    (Allow, "10.1.0.0/16"),
                ],
                twice("10.1.0.0/16", "deny 10.1.0.0/16", "allow 10.1.0.0/16"),
            ),
            // The first problem in the order of the list is reported.
            (
                vec![
                    (Deny, "10.0.0.0/8"),
                    (Allow, "10.1.0.0/16"),
                    (Allow, "192.0.2.1"),
                    (Deny, "192.0.2.1"),
                ],
                never("allow 10.1.0.0/16", "deny 10.0.0.0/8"),
            ),
            // Rules that several rules before them hold only together load.
            (
                vec![
                    (Allow, "10.0.0.0/25"),
                    (Allow, "10.0.0.128/25"),
                    (Deny, "10.0.0.0/24"),
                ],
                Ok(()),
            ),
            // Rules of disjoint networks load in any order.
            (
                vec![(Allow, "203.0.113.0/25"), (Deny, "203.0.113.128/25")],
                Ok(()),
            ),
            (
                vec![(Deny, "203.0.113.128/25"), (Allow, "203.0.113.0/25")],
                Ok(()),
            ),
            // The two examples of the docs, and a narrower network first.
            (
                vec![(Deny, "198.51.100.7"), (Allow, "198.51.100.0/24")],
                Ok(()),
            ),
            (vec![(Allow, "192.0.2.7"), (Deny, "192.0.2.0/24")], Ok(())),
            (vec![], Ok(())),
        ];
        for (rules, expected) in table {
            assert_eq!(rule_set(&rules).check_order(), expected, "{rules:?}");
        }
    }

    /// The longest-prefix decision: of the allow rules and the deny rules
    /// that match the client, the rule with the longest prefix decides.
    fn longest_prefix_decision(
        rules: &RuleSet,
        client: &Option<IpAddr>,
    ) -> Option<AccessRuleAction> {
        let client = client.as_ref()?.to_canonical();
        let longest_matching_prefix = |action| {
            rules
                .rules
                .iter()
                .filter(|rule| rule.action == action && rule.network.contains(&client))
                .map(|rule| rule.network.prefix_len())
                .max()
        };
        match (
            longest_matching_prefix(AccessRuleAction::Allow),
            longest_matching_prefix(AccessRuleAction::Deny),
        ) {
            (None, None) => None,
            (Some(_), None) => Some(AccessRuleAction::Allow),
            (Some(allow), Some(deny)) if allow > deny => Some(AccessRuleAction::Allow),
            (_, Some(_)) => Some(AccessRuleAction::Deny),
        }
    }

    /// The clients to compare on: the first and the last address of each
    /// network, each in its IPv4-mapped form too, the clients in `outside`,
    /// and a client that the node could not resolve.
    fn clients_around(rules: &RuleSet, outside: &[&str]) -> Vec<Option<IpAddr>> {
        let mut clients = vec![None];
        for rule in &rules.rules {
            for address in [rule.network.network(), rule.network.broadcast()] {
                clients.push(Some(address));
                if let IpAddr::V4(address) = address {
                    clients.push(Some(IpAddr::V6(address.to_ipv6_mapped())));
                }
            }
        }
        clients.extend(outside.iter().map(|client| ip(client)));
        clients
    }

    /// The lines that tell where the first matching rule and the rule with
    /// the longest prefix decide differently, over `clients_around` each list.
    fn decision_differences(
        lists: &[Vec<(AccessRuleAction, &str)>],
        outside: &[&str],
    ) -> Vec<String> {
        let name = |action: Option<AccessRuleAction>| {
            action.map_or("no rule".to_string(), |action| action.to_string())
        };
        let mut differences = Vec::new();
        for (index, list) in lists.iter().enumerate() {
            let rules = rule_set(list);
            for client in clients_around(&rules, outside) {
                let first = rules.deciding_action(&client);
                let longest = longest_prefix_decision(&rules, &client);
                if first != longest {
                    differences.push(format!(
                        "list {index}, client {client:?}: first match {}, longest prefix {}",
                        name(first),
                        name(longest)
                    ));
                }
            }
        }
        differences
    }

    /// For every list that the check accepts, the first matching rule decides
    /// as the matching rule with the longest prefix does. So the order never
    /// changes a decision, and the node can place a new rule itself.
    #[test]
    fn a_list_that_loads_decides_as_the_longest_prefix_did() {
        let lists = valid_lists();
        for (index, list) in lists.iter().enumerate() {
            assert_eq!(rule_set(list).check_order(), Ok(()), "list {index}");
        }
        let outside = [
            "8.8.8.8",
            "2001:4860::1",
            "::1",
            "::ffff:198.51.100.7",
            "::ffff:10.1.2.3",
            "198.51.100.200",
            "10.0.0.77",
            "2001:db8:1:2::6",
        ];
        let differences = decision_differences(&lists, &outside);
        assert!(differences.is_empty(), "{differences:#?}");
    }

    /// The comparison can find a difference: for lists that the check
    /// refuses, the first match and the longest prefix differ at the named
    /// address, and nowhere else.
    #[test]
    fn the_comparison_finds_the_difference_in_a_list_that_the_check_refuses() {
        use AccessRuleAction::{Allow, Deny};
        let refused = [
            (
                vec![(Allow, "198.51.100.0/24"), (Deny, "198.51.100.7")],
                "list 0, client Some(198.51.100.7): first match allow, longest prefix deny",
            ),
            (
                vec![(Deny, "10.0.0.0/8"), (Allow, "10.1.0.0/16")],
                "list 0, client Some(10.1.0.0): first match deny, longest prefix allow",
            ),
            (
                vec![(Allow, "10.0.0.1"), (Deny, "::ffff:10.0.0.1")],
                "list 0, client Some(10.0.0.1): first match allow, longest prefix deny",
            ),
        ];
        for (list, line) in refused {
            assert!(rule_set(&list).check_order().is_err(), "{list:?}");
            let differences = decision_differences(std::slice::from_ref(&list), &[]);
            assert!(
                differences.contains(&line.to_string()),
                "{list:?}: {differences:#?}"
            );
            assert!(
                differences
                    .iter()
                    .all(|difference| difference.starts_with("list 0, client Some(")),
                "{differences:#?}"
            );
        }
        // One narrow rule held by a wider rule before it: only its addresses.
        let differences = decision_differences(
            &[vec![(Allow, "198.51.100.0/24"), (Deny, "198.51.100.7")]],
            &["198.51.100.8"],
        );
        assert!(
            differences
                .iter()
                .all(|line| line.contains("198.51.100.7") || line.contains("::ffff:198.51.100.7")),
            "{differences:#?}"
        );
    }

    /// The allow rule that decides for `network` by the longest prefix: of the
    /// rules that hold all of the network, the one with the longest prefix,
    /// when it is an allow rule.
    fn longest_prefix_allow_rule_deciding_for(rules: &RuleSet, network: &IpNet) -> Option<IpNet> {
        let longest_holding_rule = |action| {
            rules
                .rules
                .iter()
                .filter(|rule| rule.action == action && rule.network.contains(network))
                .map(|rule| rule.network)
                .max_by_key(IpNet::prefix_len)
        };
        match (
            longest_holding_rule(AccessRuleAction::Allow),
            longest_holding_rule(AccessRuleAction::Deny),
        ) {
            (Some(allow), None) => Some(allow),
            (Some(allow), Some(deny)) if allow.prefix_len() > deny.prefix_len() => Some(allow),
            _ => None,
        }
    }

    /// The networks to compare on: each rule, and the blocklist key of the
    /// first and the last address of each rule, as a `/32`, a `/64` and a
    /// `/128` network, then the networks in `extra`.
    fn networks_around(rules: &RuleSet, extra: &[&str]) -> Vec<IpNet> {
        let mut networks = Vec::new();
        for rule in &rules.rules {
            networks.push(rule.network);
            for address in [rule.network.network(), rule.network.broadcast()] {
                networks.push(IpNet::from(address));
                if let IpAddr::V6(address) = address {
                    networks.push(IpNet::V6(ipnet::Ipv6Net::new(address, 64).unwrap().trunc()));
                }
            }
        }
        networks.extend(
            extra
                .iter()
                .map(|network| network.parse::<IpNet>().unwrap()),
        );
        networks
    }

    /// The lines that tell where the first rule that holds the whole network
    /// and the rule with the longest prefix decide differently for a network.
    fn allow_rule_differences(
        lists: &[Vec<(AccessRuleAction, &str)>],
        extra: &[&str],
    ) -> Vec<String> {
        let mut differences = Vec::new();
        for (index, list) in lists.iter().enumerate() {
            let rules = rule_set(list);
            for network in networks_around(&rules, extra) {
                let first = rules.allow_rule_deciding_for(&network);
                let longest = longest_prefix_allow_rule_deciding_for(&rules, &network);
                if first != longest {
                    differences.push(format!(
                        "list {index}, network {network}: first rule {first:?}, longest prefix \
                         {longest:?}"
                    ));
                }
            }
        }
        differences
    }

    /// The lists that the check accepts, which the comparisons with the
    /// longest-prefix decision run on.
    fn valid_lists() -> Vec<Vec<(AccessRuleAction, &'static str)>> {
        use AccessRuleAction::{Allow, Deny};
        vec![
            vec![(Deny, "198.51.100.7"), (Allow, "198.51.100.0/24")],
            vec![(Allow, "192.0.2.7"), (Deny, "192.0.2.0/24")],
            vec![
                (Allow, "10.1.2.0/24"),
                (Deny, "10.1.0.0/16"),
                (Allow, "10.0.0.0/8"),
            ],
            vec![(Allow, "203.0.113.0/25"), (Deny, "203.0.113.128/25")],
            vec![(Deny, "203.0.113.128/25"), (Allow, "203.0.113.0/25")],
            vec![(Allow, "203.0.113.0/24"), (Deny, "0.0.0.0/0")],
            vec![(Allow, "192.0.2.1/32"), (Deny, "192.0.2.2/32")],
            vec![
                (Deny, "2001:db8:1:2::5/128"),
                (Allow, "2001:db8:1:2::/64"),
                (Deny, "2001:db8::/32"),
            ],
            vec![(Allow, "2001:db8::/32"), (Deny, "::/0")],
            vec![(Deny, "::1"), (Allow, "::/0")],
            vec![(Deny, "::/0"), (Allow, "0.0.0.0/0")],
            vec![(Allow, "0.0.0.0/0"), (Deny, "::/0")],
            vec![(Deny, "10.0.0.0/16"), (Allow, "::ffff:10.0.0.0/104")],
            vec![
                (Allow, "10.0.0.0/25"),
                (Allow, "10.0.0.128/25"),
                (Deny, "10.0.0.0/24"),
            ],
            vec![
                (Allow, "2001:db8:1::/64"),
                (Deny, "2001:db8:1::/48"),
                (Allow, "2001:db8::/32"),
            ],
        ]
    }

    /// For every list that the check accepts, the allow rule that decides for
    /// a network as a whole is the one that the longest prefix gives. The lift
    /// of blocks and the check of a breach use it.
    #[test]
    fn the_allow_rule_that_decides_for_a_network_is_the_one_the_longest_prefix_gave() {
        use AccessRuleAction::{Allow, Deny};
        let lists = vec![
            vec![(Deny, "198.51.100.7"), (Allow, "198.51.100.0/24")],
            vec![(Allow, "192.0.2.7"), (Deny, "192.0.2.0/24")],
            vec![
                (Allow, "10.1.2.0/24"),
                (Deny, "10.1.0.0/16"),
                (Allow, "10.0.0.0/8"),
            ],
            vec![(Allow, "203.0.113.0/24"), (Deny, "0.0.0.0/0")],
            vec![
                (Deny, "2001:db8:1:2::5/128"),
                (Allow, "2001:db8:1:2::/64"),
                (Deny, "2001:db8::/32"),
            ],
            vec![
                (Deny, "2001:db8:1:2::5"),
                (Deny, "2001:db8:1:3::/64"),
                (Allow, "2001:db8:1::/48"),
            ],
            vec![(Allow, "2001:db8::/32"), (Deny, "::/0")],
            vec![(Deny, "::/0"), (Allow, "0.0.0.0/0")],
            vec![(Deny, "10.0.0.0/16"), (Allow, "::ffff:10.0.0.0/104")],
            vec![
                (Allow, "10.0.0.0/25"),
                (Allow, "10.0.0.128/25"),
                (Deny, "10.0.0.0/24"),
            ],
            vec![(Allow, "203.0.113.0/25"), (Deny, "203.0.113.128/25")],
        ];
        for (index, list) in lists.iter().enumerate() {
            assert_eq!(rule_set(list).check_order(), Ok(()), "list {index}");
        }
        let extra = [
            "8.8.8.8/32",
            "2001:4860::/64",
            "10.0.0.0/23",
            "2001:db8:1:2::/64",
        ];
        let differences = allow_rule_differences(&lists, &extra);
        assert!(differences.is_empty(), "{differences:#?}");
    }

    /// The comparison can find a difference: for lists that the check
    /// refuses, the rule that decides for the network differs.
    #[test]
    fn the_comparison_of_allow_rules_finds_the_difference_in_a_list_that_the_check_refuses() {
        use AccessRuleAction::{Allow, Deny};
        let refused = [
            (
                vec![(Allow, "198.51.100.0/24"), (Deny, "198.51.100.7")],
                "list 0, network 198.51.100.7/32: first rule Some(198.51.100.0/24), longest \
                 prefix None",
            ),
            (
                vec![(Deny, "10.0.0.0/8"), (Allow, "10.1.0.0/16")],
                "list 0, network 10.1.0.0/16: first rule None, longest prefix \
                 Some(10.1.0.0/16)",
            ),
        ];
        for (list, line) in refused {
            assert!(rule_set(&list).check_order().is_err(), "{list:?}");
            let differences = allow_rule_differences(std::slice::from_ref(&list), &[]);
            assert!(
                differences.contains(&line.to_string()),
                "{list:?}: {differences:#?}"
            );
        }
    }

    /// The allow rule that decides for at least one address of `network` by
    /// the longest prefix: an allow rule that overlaps the network, unless one
    /// longer deny rule holds all of the overlap.
    fn longest_prefix_allow_rule_deciding_inside(
        rules: &RuleSet,
        network: &IpNet,
    ) -> Option<IpNet> {
        let of = |action| {
            rules
                .rules
                .iter()
                .filter(move |rule| rule.action == action)
                .map(|rule| rule.network)
        };
        of(AccessRuleAction::Allow).find(|allow| {
            let overlap = if allow.contains(network) {
                *network
            } else if network.contains(allow) {
                *allow
            } else {
                return false;
            };
            !of(AccessRuleAction::Deny)
                .any(|deny| deny.prefix_len() > allow.prefix_len() && deny.contains(&overlap))
        })
    }

    /// The deny rule that decides for every address of `network` by the
    /// longest prefix: the longest deny rule that holds the network, when no
    /// allow rule decides for an address of it.
    fn longest_prefix_deny_rule_deciding_for_all_of(
        rules: &RuleSet,
        network: &IpNet,
    ) -> Option<IpNet> {
        if longest_prefix_allow_rule_deciding_inside(rules, network).is_some() {
            return None;
        }
        rules
            .rules
            .iter()
            .filter(|rule| rule.action == AccessRuleAction::Deny && rule.network.contains(network))
            .map(|rule| rule.network)
            .max_by_key(IpNet::prefix_len)
    }

    /// The lines that tell where the rule order and the longest prefix decide
    /// differently for the deny rule of the notes, over the networks around
    /// each list.
    fn note_helper_differences(
        lists: &[Vec<(AccessRuleAction, &str)>],
        extra: &[&str],
    ) -> Vec<String> {
        let mut differences = Vec::new();
        for (index, list) in lists.iter().enumerate() {
            let rules = rule_set(list);
            for network in networks_around(&rules, extra) {
                let order = rules.deny_rule_holding_all_of(&network);
                let longest = longest_prefix_deny_rule_deciding_for_all_of(&rules, &network);
                if order != longest {
                    differences.push(format!(
                        "list {index}, network {network}, deny rule for all of: rule order \
                         {order:?}, longest prefix {longest:?}"
                    ));
                }
            }
        }
        differences
    }

    /// For every list that the check accepts, the helpers of the notes name the
    /// rules that the longest prefix gives.
    #[test]
    fn the_helpers_of_the_notes_name_the_rules_that_the_longest_prefix_gave() {
        let lists = valid_lists();
        let extra = [
            "8.8.8.8/32",
            "2001:4860::/64",
            "10.0.0.0/23",
            "2001:db8:1:2::/64",
        ];
        let differences = note_helper_differences(&lists, &extra);
        assert!(differences.is_empty(), "{differences:#?}");
    }

    /// The comparison can find a difference: for lists that the check
    /// refuses, the deny rule of the notes differs from the longest prefix.
    #[test]
    fn the_comparison_of_the_note_helpers_finds_the_difference_in_a_list_that_the_check_refuses() {
        use AccessRuleAction::{Allow, Deny};
        let refused = [
            (
                vec![(Allow, "198.51.100.0/24"), (Deny, "198.51.100.7")],
                "list 0, network 198.51.100.7/32, deny rule for all of: rule order None, \
                 longest prefix Some(198.51.100.7/32)",
            ),
            (
                vec![(Allow, "10.0.0.0/8"), (Deny, "10.1.0.0/16")],
                "list 0, network 10.1.0.0/16, deny rule for all of: rule order None, longest \
                 prefix Some(10.1.0.0/16)",
            ),
        ];
        for (list, line) in refused {
            assert!(rule_set(&list).check_order().is_err(), "{list:?}");
            let differences = note_helper_differences(std::slice::from_ref(&list), &[]);
            assert!(
                differences.contains(&line.to_string()),
                "{list:?}: {differences:#?}"
            );
        }
    }

    /// What a request changed in the refusal and rule counters.
    #[derive(Debug, PartialEq, Eq)]
    struct Counters {
        allow_rule: u64,
        deny_rule: u64,
        blocklist: u64,
        default_deny: u64,
        dry_run_deny_rule: u64,
        dry_run_blocklist: u64,
        dry_run_default_deny: u64,
        blocked_at_protocol: u64,
        unresolved_client: u64,
    }

    impl Counters {
        const NONE: Self = Self {
            allow_rule: 0,
            deny_rule: 0,
            blocklist: 0,
            default_deny: 0,
            dry_run_deny_rule: 0,
            dry_run_blocklist: 0,
            dry_run_default_deny: 0,
            blocked_at_protocol: 0,
            unresolved_client: 0,
        };

        fn of(metrics: &TrafficControllerMetrics) -> Self {
            Self {
                allow_rule: metrics.allow_rule_requests.get(),
                deny_rule: metrics.deny_rule_requests.get(),
                blocklist: metrics.blocklist_requests.get(),
                default_deny: metrics.default_deny_requests.get(),
                dry_run_deny_rule: metrics.num_dry_run_deny_rule_requests.get(),
                dry_run_blocklist: metrics.num_dry_run_blocked_requests.get(),
                dry_run_default_deny: metrics.num_dry_run_default_deny_requests.get(),
                blocked_at_protocol: metrics.requests_blocked_at_protocol.get(),
                unresolved_client: metrics.unresolved_client_requests.get(),
            }
        }
    }

    /// Why a request is refused, as the operator sees it in the counters.
    #[derive(Clone, Copy, Debug)]
    enum Effect {
        Allowed,
        DenyRule,
        Blocklist,
        DefaultDeny,
        NoRuleServed,
    }

    /// The counters one request moves, outside dry run and under dry run:
    /// the goal of the operator docs, not the code. Outside dry run a refusal
    /// also counts in `requests_blocked_at_protocol`; under dry run it counts
    /// in the dry-run counter of its kind instead.
    fn counters_of(effect: Effect, dry_run: bool, unresolved: bool) -> Counters {
        let mut counters = Counters::NONE;
        counters.unresolved_client = unresolved as u64;
        match (effect, dry_run) {
            (Effect::Allowed, _) => counters.allow_rule = 1,
            (Effect::NoRuleServed, _) => {}
            (Effect::DenyRule, false) => {
                (counters.deny_rule, counters.blocked_at_protocol) = (1, 1)
            }
            (Effect::Blocklist, false) => {
                (counters.blocklist, counters.blocked_at_protocol) = (1, 1)
            }
            (Effect::DefaultDeny, false) => {
                (counters.default_deny, counters.blocked_at_protocol) = (1, 1)
            }
            (Effect::DenyRule, true) => counters.dry_run_deny_rule = 1,
            (Effect::Blocklist, true) => counters.dry_run_blocklist = 1,
            (Effect::DefaultDeny, true) => counters.dry_run_default_deny = 1,
        }
        counters
    }

    /// For each list and client: the decision and every counter that the
    /// request moves, outside dry run and under dry run.
    #[tokio::test]
    async fn each_request_has_one_decision_and_moves_the_counters_of_its_cause() {
        use AccessRuleAction::{Allow, Deny};
        use ClientAccess::{Allowed, Limited, Refused};
        let docs_deny_first = vec![(Deny, "198.51.100.7"), (Allow, "198.51.100.0/24")];
        let docs_allow_first = vec![(Allow, "192.0.2.7"), (Deny, "192.0.2.0/24")];
        // (rules, default, client, blocked by a policy, decision, cause)
        let rows = [
            (
                &docs_deny_first,
                DefaultAction::Limit,
                "198.51.100.7",
                false,
                Refused,
                Effect::DenyRule,
            ),
            (
                &docs_deny_first,
                DefaultAction::Limit,
                "198.51.100.8",
                false,
                Allowed,
                Effect::Allowed,
            ),
            (
                &docs_deny_first,
                DefaultAction::Limit,
                "203.0.113.1",
                false,
                Limited,
                Effect::NoRuleServed,
            ),
            (
                &docs_allow_first,
                DefaultAction::Limit,
                "192.0.2.7",
                false,
                Allowed,
                Effect::Allowed,
            ),
            (
                &docs_allow_first,
                DefaultAction::Limit,
                "192.0.2.8",
                false,
                Refused,
                Effect::DenyRule,
            ),
            (
                &docs_allow_first,
                DefaultAction::Limit,
                "::ffff:192.0.2.8",
                false,
                Refused,
                Effect::DenyRule,
            ),
            (
                &docs_allow_first,
                DefaultAction::Deny,
                "192.0.2.7",
                false,
                Allowed,
                Effect::Allowed,
            ),
            (
                &docs_allow_first,
                DefaultAction::Deny,
                "192.0.2.8",
                false,
                Refused,
                Effect::DenyRule,
            ),
            (
                &docs_deny_first,
                DefaultAction::Deny,
                "203.0.113.1",
                false,
                Refused,
                Effect::DefaultDeny,
            ),
            (
                &docs_deny_first,
                DefaultAction::Limit,
                "203.0.113.1",
                true,
                Refused,
                Effect::Blocklist,
            ),
            (
                &docs_deny_first,
                DefaultAction::Deny,
                "203.0.113.1",
                true,
                Refused,
                Effect::Blocklist,
            ),
            (
                &docs_deny_first,
                DefaultAction::Limit,
                "198.51.100.8",
                true,
                Allowed,
                Effect::Allowed,
            ),
            (
                &docs_deny_first,
                DefaultAction::Limit,
                "198.51.100.7",
                true,
                Refused,
                Effect::DenyRule,
            ),
        ];
        for (rules, default, client, blocked, access, effect) in rows {
            for dry_run in [false, true] {
                let manager = manager(PolicyConfig {
                    dry_run,
                    ..with_ordered_rules(rules, default)
                });
                let client = ip(client);
                if blocked {
                    manager.block_client(client.unwrap().to_canonical(), BlockReason::Spam);
                }
                let expected_access = match (access, dry_run) {
                    (Refused, true) => Allowed,
                    (access, _) => access,
                };
                assert_eq!(
                    manager.check(&client, &None),
                    expected_access,
                    "{rules:?} {default:?} {client:?} blocked {blocked} dry run {dry_run}"
                );
                assert_eq!(
                    Counters::of(&manager.metrics),
                    counters_of(effect, dry_run, false),
                    "{rules:?} {default:?} {client:?} blocked {blocked} dry run {dry_run}"
                );
            }
        }
        // A client the node could not resolve matches no rule, so the default
        // action decides, with or without rules.
        for (rules, default, effect) in [
            (
                &docs_deny_first[..],
                DefaultAction::Deny,
                Effect::DefaultDeny,
            ),
            (
                &docs_deny_first[..],
                DefaultAction::Limit,
                Effect::NoRuleServed,
            ),
            (&[][..], DefaultAction::Limit, Effect::NoRuleServed),
        ] {
            for dry_run in [false, true] {
                let manager = manager(PolicyConfig {
                    dry_run,
                    ..with_ordered_rules(rules, default)
                });
                let expected_access = match (effect, dry_run) {
                    (Effect::DefaultDeny, false) => Refused,
                    (Effect::DefaultDeny, true) => Allowed,
                    _ => Limited,
                };
                assert_eq!(
                    manager.check(&None, &None),
                    expected_access,
                    "{rules:?} {default:?} dry run {dry_run}"
                );
                assert_eq!(
                    Counters::of(&manager.metrics),
                    counters_of(effect, dry_run, true),
                    "{rules:?} {default:?} dry run {dry_run}"
                );
            }
        }
    }

    /// What a resolution gives, in plain strings: the client, the reason when
    /// the walk stopped and a forwarder is the client, and the forwarders that
    /// the request passed through.
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Client {
            client: String,
            chain: Vec<String>,
        },
        ForwarderAsClient {
            client: String,
            reason: &'static str,
            chain: Vec<String>,
        },
        NotUtf8 {
            chain: Vec<String>,
        },
    }

    /// A planted fault of [`reference_outcome`] and of the access that the
    /// oracle expects, to show that the inputs of the oracle tell it from a
    /// correct reference.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fault {
        None,
        StopsAfterOneStep,
        ReadsTheLastEntryAtEveryStep,
        ChainKeepsOnlyTheFirstForwarder,
        OneCursorForAllHeaders,
        StopsAtAnotherHeader,
        ClientIsThePreviousForwarderOnTheCap,
        ForwarderIsNotCharged,
        LoopbackIsDecidedByThePeer,
        OnlyIpv4LoopbackIsLoopback,
        RulesDecideForTheFirstForwarder,
    }

    /// The reference resolution: a plain walk over strings, written from the
    /// rule and not from the production code. `listed` holds the forwarders by
    /// exact address, `other_header` those of them that read `x-other-header`
    /// and not `x-forwarded-for`, `max_hops` is the most steps that the walk
    /// takes, and `entries` and `other_entries` are the entries of the two
    /// headers in order.
    fn reference_outcome(
        listed: &[&str],
        other_header: &[&str],
        max_hops: usize,
        headers: [&[&[u8]]; 2],
        peer: &str,
        fault: Fault,
        reached: &mut BTreeMap<&'static str, u64>,
    ) -> Outcome {
        let mut reach = |branch: &'static str| *reached.entry(branch).or_default() += 1;
        if !listed.contains(&peer) {
            reach("direct_client");
            return Outcome::Client {
                client: peer.to_string(),
                chain: vec![],
            };
        }
        let mut chain: Vec<String> = vec![];
        let mut used = [0usize; 2];
        let mut current = peer.to_string();
        let mut previous = peer.to_string();
        let mut steps = 0;
        let mut named_itself = false;
        loop {
            if !listed.contains(&current.as_str()) {
                reach("client_is_no_forwarder");
                return Outcome::Client {
                    client: current,
                    chain,
                };
            }
            let chain_keeps_current =
                fault != Fault::ChainKeepsOnlyTheFirstForwarder || chain.is_empty();
            if chain.last() != Some(&current) && chain_keeps_current {
                chain.push(current.clone());
            }
            let stop = |chain: Vec<String>, client: &str, reason: &'static str| {
                Outcome::ForwarderAsClient {
                    client: client.to_string(),
                    reason,
                    chain,
                }
            };
            let itself = || Outcome::Client {
                client: current.clone(),
                chain: chain.clone(),
            };
            if steps >= max_hops {
                if named_itself {
                    reach("cap_named_itself");
                    return itself();
                }
                reach("cap_too_many_forwarders");
                let client = if fault == Fault::ClientIsThePreviousForwarderOnTheCap {
                    &previous
                } else {
                    &current
                };
                return stop(chain.clone(), client, "too_many_forwarders");
            }
            let header = usize::from(other_header.contains(&current.as_str()));
            if fault == Fault::StopsAtAnotherHeader && header == 1 && current != peer {
                return stop(chain.clone(), &current, "other_header");
            }
            let cursor = if fault == Fault::OneCursorForAllHeaders {
                0
            } else {
                header
            };
            let entries = headers[header];
            let Some(index) = entries.len().checked_sub(used[cursor] + 1) else {
                if named_itself {
                    reach("no_entry_named_itself");
                    return itself();
                }
                let reason = if entries.is_empty() {
                    "no_header"
                } else {
                    "too_few_entries"
                };
                reach(reason);
                return stop(chain.clone(), &current, reason);
            };
            if header == 1 {
                reach("other_header_read");
            }
            if fault != Fault::ReadsTheLastEntryAtEveryStep {
                used[cursor] += 1;
            }
            let Ok(text) = std::str::from_utf8(entries[index]) else {
                reach("not_utf8");
                return Outcome::NotUtf8 { chain };
            };
            let Ok(address) = text.parse::<IpAddr>() else {
                reach("not_an_address");
                return stop(chain.clone(), &current, "not_an_address");
            };
            let writer_on_loopback = if fault == Fault::LoopbackIsDecidedByThePeer {
                peer.parse::<IpAddr>().unwrap().is_loopback()
            } else {
                current.parse::<IpAddr>().unwrap().is_loopback()
            };
            let address_is_loopback = if fault == Fault::OnlyIpv4LoopbackIsLoopback {
                address == IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                address.is_loopback()
            };
            if address.is_unspecified() {
                reach("unspecified_address");
                return stop(chain.clone(), &current, "not_a_user");
            }
            if address_is_loopback && !writer_on_loopback {
                reach("loopback_of_a_remote_writer");
                return stop(chain.clone(), &current, "not_a_user");
            }
            if address_is_loopback {
                reach("loopback_of_a_loopback_writer");
            }
            named_itself = address.to_string() == current;
            previous = current;
            current = address.to_string();
            steps += 1;
            if fault == Fault::StopsAfterOneStep {
                return Outcome::Client {
                    client: current,
                    chain,
                };
            }
        }
    }

    /// What the production resolution gives, as an [`Outcome`].
    fn production_outcome(
        manager: &ClientAccessManager,
        peer: &str,
        headers: [&[&[u8]]; 2],
    ) -> (Outcome, RequestClient) {
        let mut header_map = http::HeaderMap::new();
        for (name, entries) in ["x-forwarded-for", "x-other-header"]
            .into_iter()
            .zip(headers)
        {
            if !entries.is_empty() {
                header_map.append(
                    name,
                    http::HeaderValue::from_bytes(&entries.join(&b","[..]))
                        .expect("a valid header value"),
                );
            }
        }
        let headers = header_map;
        let resolution = manager.resolve_client(ip(peer), &headers);
        let chain_of = |chain: ForwarderChain| {
            chain
                .addresses()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        let outcome = match (&resolution.client, resolution.status()) {
            (RequestClient::Direct(client), _) => Outcome::Client {
                client: client.to_string(),
                chain: vec![],
            },
            (RequestClient::NamedByForwarder { forwarders, user }, _) => Outcome::Client {
                client: user.to_string(),
                chain: chain_of(forwarders.clone()),
            },
            (
                RequestClient::ForwarderTakenAsClient {
                    forwarders,
                    forwarder,
                },
                ClientIpStatus::ForwarderTakenAsClient { reason, .. },
            ) => Outcome::ForwarderAsClient {
                client: forwarder.to_string(),
                reason: reason.label(),
                chain: chain_of(forwarders.clone()),
            },
            (
                RequestClient::ForwarderTakenAsClient { forwarders, .. },
                ClientIpStatus::ForwarderEntryNotUtf8 { .. },
            ) => Outcome::NotUtf8 {
                chain: chain_of(forwarders.clone()),
            },
            other => panic!("{other:?}"),
        };
        (outcome, resolution.client)
    }

    /// The forwarders by address, and those of them that read another header.
    type OracleList = (Vec<&'static str>, Vec<&'static str>);

    /// The forwarder lists, `max-hops`, the peers and the header entries that
    /// the oracle compares: every `x-forwarded-for` header of up to five
    /// entries over seven symbols, which holds loops, the step limit, a listed
    /// loopback address, an unspecified address, a text that is no address, and
    /// a byte that is not UTF-8.
    fn oracle_inputs() -> (Vec<OracleList>, Vec<Vec<&'static [u8]>>) {
        let all = ["10.0.0.5", "10.0.0.6", "10.0.0.7", "10.0.0.8", "10.0.0.9"];
        let mut lists: Vec<OracleList> = (1..=5)
            .map(|count| (all[..count].to_vec(), vec![]))
            .collect();
        lists.push((vec!["10.0.0.5", "127.0.0.1"], vec![]));
        lists.push((vec!["127.0.0.1", "10.0.0.5", "10.0.0.6"], vec![]));
        lists.push((vec!["127.0.0.1", "10.0.0.5", "10.0.0.6"], vec!["10.0.0.5"]));
        lists.push((all[..3].to_vec(), vec!["10.0.0.6"]));
        lists.push((all[..3].to_vec(), vec!["10.0.0.5"]));
        lists.push((all[..3].to_vec(), vec!["10.0.0.6", "10.0.0.7"]));
        lists.push((all[..4].to_vec(), vec!["10.0.0.7"]));
        let symbols: [&[u8]; 7] = [
            b"10.0.0.5",
            b"10.0.0.6",
            b"10.0.0.7",
            b"198.51.100.7",
            b"0.0.0.0",
            b"not-an-address",
            b"\x80",
        ];
        let mut headers: Vec<Vec<&[u8]>> = vec![vec![]];
        let mut last_length = vec![vec![]];
        for _ in 0..5 {
            let mut longer = Vec::new();
            for header in &last_length {
                for symbol in symbols {
                    let mut header = header.clone();
                    header.push(symbol);
                    longer.push(header);
                }
            }
            headers.extend(longer.clone());
            last_length = longer;
        }
        // The loopback addresses of both families, in headers of up to three
        // entries.
        let loopback_symbols: [&[u8]; 5] = [
            b"10.0.0.5",
            b"10.0.0.6",
            b"198.51.100.7",
            b"127.0.0.1",
            b"::1",
        ];
        let mut with_loopback: Vec<Vec<&[u8]>> = vec![vec![]];
        let mut last_length = vec![vec![]];
        for _ in 0..3 {
            let mut longer = Vec::new();
            for header in &last_length {
                for symbol in loopback_symbols {
                    let mut header = header.clone();
                    header.push(symbol);
                    longer.push(header);
                }
            }
            with_loopback.extend(longer.clone());
            last_length = longer;
        }
        headers.extend(with_loopback.into_iter().filter(|header| {
            header
                .iter()
                .any(|entry| *entry == b"127.0.0.1" || *entry == b"::1")
        }));
        (lists, headers)
    }

    fn oracle_manager(
        listed: &[&str],
        other_header: &[&str],
        max_hops: usize,
        access: OracleAccess,
    ) -> ClientAccessManager {
        let mut policy_config = match access {
            OracleAccess::DenyRuleForTheSecondForwarder => {
                with_rules(&[], &["10.0.0.6"], DefaultAction::Limit)
            }
            OracleAccess::DefaultDenyWithAllowRules => {
                with_rules(&ALLOWED_BY_THE_ORACLE, &[], DefaultAction::Deny)
            }
        };
        policy_config.access_rules.max_hops = max_hops;
        policy_config.access_rules.forwarders = listed
            .iter()
            .map(|address| Forwarder {
                network: address.to_string(),
                header: other_header.contains(address).then(|| ForwarderHeader {
                    name: "x-other-header".to_string(),
                }),
            })
            .collect();
        manager(policy_config)
    }

    /// The access rules that the oracle checks a resolution against.
    #[derive(Clone, Copy)]
    enum OracleAccess {
        /// A deny rule for `10.0.0.6` and the default action `limit`: a request
        /// is refused when `10.0.0.6` is its client or a forwarder of its chain.
        DenyRuleForTheSecondForwarder,
        /// The default action `deny` and allow rules for [`ALLOWED_BY_THE_ORACLE`]:
        /// a request is served with no limit when its client is one of them, and
        /// refused otherwise.
        DefaultDenyWithAllowRules,
    }

    /// The addresses that an allow rule of the oracle serves: the first
    /// forwarder, and a user.
    const ALLOWED_BY_THE_ORACLE: [&str; 2] = ["10.0.0.5", "198.51.100.7"];

    /// The entries of `x-other-header` that the oracle pairs with each
    /// `x-forwarded-for` header, for a list of forwarders that read it.
    const OTHER_HEADERS: [&[&[u8]]; 4] = [
        &[],
        &[b"10.0.0.7"],
        &[b"198.51.100.7", b"10.0.0.5"],
        &[b"10.0.0.6", b"198.51.100.7", b"10.0.0.6"],
    ];

    /// What an oracle run found: the differences, and how often the reference
    /// reached each of its branches.
    struct OracleRun {
        differences: Vec<String>,
        reached: BTreeMap<&'static str, u64>,
    }

    /// Every difference between the reference and the production resolution,
    /// and between the access that the oracle expects and the access that the
    /// manager decides, for the connecting forwarder `listed[0]` and for a peer
    /// that is no forwarder, under each of [`OracleAccess`]. Each difference
    /// names its input. It stops once it holds more than `stop_after`
    /// differences.
    fn oracle_differences(fault: Fault, stop_after: usize) -> OracleRun {
        let (lists, headers) = oracle_inputs();
        let mut run = OracleRun {
            differences: Vec::new(),
            reached: BTreeMap::new(),
        };
        for (listed, other_header) in &lists {
            let other_headers: &[&[&[u8]]] = if other_header.is_empty() {
                &OTHER_HEADERS[..1]
            } else {
                &OTHER_HEADERS
            };
            for max_hops in 1..=5 {
                for access_rules in [
                    OracleAccess::DenyRuleForTheSecondForwarder,
                    OracleAccess::DefaultDenyWithAllowRules,
                ] {
                    let manager = oracle_manager(listed, other_header, max_hops, access_rules);
                    let rules_only =
                        matches!(access_rules, OracleAccess::DefaultDenyWithAllowRules);
                    for entries in &headers {
                        if run.differences.len() > stop_after {
                            return run;
                        }
                        if rules_only && (entries.len() > 3 || max_hops == 3 || max_hops == 4) {
                            continue;
                        }
                        for other_entries in other_headers {
                            for peer in [listed[0], "203.0.113.9"] {
                                let input = [entries.as_slice(), other_entries];
                                let expected = reference_outcome(
                                    listed,
                                    other_header,
                                    max_hops,
                                    input,
                                    peer,
                                    fault,
                                    &mut run.reached,
                                );
                                let (actual, client) = production_outcome(&manager, peer, input);
                                let label = format!(
                                    "{listed:?} {other_header:?} max-hops {max_hops} peer {peer} \
                                     {entries:?} {other_entries:?}"
                                );
                                if !rules_only && expected != actual {
                                    run.differences
                                        .push(format!("{label}: {expected:?} / {actual:?}"));
                                }
                                let Some(expected_access) =
                                    expected_access(access_rules, listed, &expected, fault)
                                else {
                                    continue;
                                };
                                let access = manager.check_resolved(&client);
                                if access != expected_access {
                                    run.differences.push(format!(
                                        "access {access:?}, expected {expected_access:?}: {label}"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        run
    }

    /// The access that the goal gives a request that the reference resolved
    /// to `expected`, under `access_rules`, or `None` for a request that the
    /// node refuses before the check.
    fn expected_access(
        access_rules: OracleAccess,
        listed: &[&str],
        expected: &Outcome,
        fault: Fault,
    ) -> Option<ClientAccess> {
        let (chain, client) = match expected {
            Outcome::Client { chain, client }
            | Outcome::ForwarderAsClient { chain, client, .. } => (chain, client),
            Outcome::NotUtf8 { .. } => return None,
        };
        Some(match access_rules {
            OracleAccess::DenyRuleForTheSecondForwarder => {
                let refused =
                    client == "10.0.0.6" || chain.iter().any(|forwarder| forwarder == "10.0.0.6");
                if refused {
                    ClientAccess::Refused
                } else if listed.contains(&client.as_str()) && fault == Fault::ForwarderIsNotCharged
                {
                    ClientAccess::Allowed
                } else {
                    ClientAccess::Limited
                }
            }
            OracleAccess::DefaultDenyWithAllowRules => {
                let decided_for = match (fault, chain.first()) {
                    (Fault::RulesDecideForTheFirstForwarder, Some(first)) => first,
                    _ => client,
                };
                if ALLOWED_BY_THE_ORACLE.contains(&decided_for.as_str()) {
                    ClientAccess::Allowed
                } else {
                    ClientAccess::Refused
                }
            }
        })
    }

    /// The branches of [`reference_outcome`] that the inputs of the oracle must
    /// reach, so that a branch that no input reaches cannot hide a difference.
    const BRANCHES_OF_THE_REFERENCE: [&str; 13] = [
        "direct_client",
        "client_is_no_forwarder",
        "cap_named_itself",
        "cap_too_many_forwarders",
        "no_entry_named_itself",
        "no_header",
        "too_few_entries",
        "other_header_read",
        "not_utf8",
        "not_an_address",
        "unspecified_address",
        "loopback_of_a_remote_writer",
        "loopback_of_a_loopback_writer",
    ];

    /// The production resolution agrees with the reference on every input. A
    /// deny rule for 10.0.0.6 refuses a request exactly when 10.0.0.6 is a
    /// forwarder of its chain. Under the default action `deny`, the allow rules
    /// decide for the client where the walk stopped, whatever forwarder came
    /// first. Every request that the node serves is limited or allowed, and the
    /// client may be a listed forwarder. Every branch of the reference is
    /// reached.
    #[tokio::test]
    async fn the_resolution_agrees_with_the_reference_on_every_input() {
        let OracleRun {
            differences,
            reached,
        } = oracle_differences(Fault::None, usize::MAX);
        assert!(
            differences.is_empty(),
            "{} differences, the first ones:\n{}",
            differences.len(),
            differences
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        for branch in BRANCHES_OF_THE_REFERENCE {
            assert!(
                reached.get(branch).copied().unwrap_or(0) > 0,
                "no input reaches the branch {branch}: {reached:?}"
            );
        }
    }

    /// Positive control of the oracle: each planted fault of the reference
    /// shows up as differences.
    #[tokio::test]
    async fn the_oracle_finds_each_planted_fault_of_the_reference() {
        for (fault, least) in [
            (Fault::StopsAfterOneStep, 100),
            (Fault::ReadsTheLastEntryAtEveryStep, 100),
            (Fault::ChainKeepsOnlyTheFirstForwarder, 100),
            (Fault::OneCursorForAllHeaders, 100),
            (Fault::StopsAtAnotherHeader, 100),
            (Fault::ClientIsThePreviousForwarderOnTheCap, 100),
            (Fault::ForwarderIsNotCharged, 100),
            (Fault::LoopbackIsDecidedByThePeer, 10),
            (Fault::OnlyIpv4LoopbackIsLoopback, 10),
            (Fault::RulesDecideForTheFirstForwarder, 100),
        ] {
            let differences = oracle_differences(fault, least).differences;
            assert!(
                differences.len() > least,
                "the planted fault {fault:?} is found in only {} inputs",
                differences.len()
            );
        }
    }

    const PROXY_HEADER_NAMES: [&str; 3] = ["x-forwarded-for", "x-real-ip", "cf-connecting-ip"];
    /// The user, then the forwarders P1 (nearest the user), P2 and P3, which
    /// connects to the node.
    const PROXY_CHAIN: [&str; 4] = ["198.51.100.7", "10.0.0.7", "10.0.0.6", "10.0.0.5"];
    const SPOOFED_ENTRIES: &str = "198.51.100.66, 10.0.0.5";

    /// The headers that the node receives when the user writes
    /// [`SPOOFED_ENTRIES`] into each of [`PROXY_HEADER_NAMES`], and each
    /// forwarder, from P1 to P3, writes the address of its peer into its own
    /// header `names[i]`: it appends to the header, or it sets the header.
    fn proxy_chain_headers(names: [&str; 3], proxies_set_their_header: bool) -> http::HeaderMap {
        let mut values = PROXY_HEADER_NAMES.map(|_| SPOOFED_ENTRIES.to_string());
        for (name, peer) in names.iter().zip(PROXY_CHAIN) {
            let index = PROXY_HEADER_NAMES.iter().position(|n| n == name).unwrap();
            if proxies_set_their_header {
                values[index] = peer.to_string();
            } else {
                values[index] = format!("{}, {peer}", values[index]);
            }
        }
        let mut headers = http::HeaderMap::new();
        for (name, value) in PROXY_HEADER_NAMES.into_iter().zip(values) {
            headers.append(name, http::HeaderValue::from_str(&value).unwrap());
        }
        headers
    }

    /// The access that the goal gives for a request through three forwarders
    /// with `max_hops` and a deny rule for `denied`: with 3 or more steps the
    /// user is the client and is charged; with 2 the client is P1, and with 1
    /// it is P2, and a forwarder is charged as any client. A deny rule refuses the
    /// request when the walk passes the forwarder, and the walk passes P3, P2
    /// and P1 in this order up to `max_hops` steps.
    fn proxy_chain_goal(max_hops: usize, denied: &str) -> (RequestClient, ClientAccess) {
        let [user, p1, p2, p3] = PROXY_CHAIN;
        let (client, access, chain) = match max_hops {
            1 => (
                taken_as_client(&[p3, p2], p2),
                ClientAccess::Limited,
                vec![p3, p2],
            ),
            2 => (
                taken_as_client(&[p3, p2, p1], p1),
                ClientAccess::Limited,
                vec![p3, p2, p1],
            ),
            _ => (
                RequestClient::NamedByForwarder {
                    forwarders: chain_of(&[p3, p2, p1]),
                    user: user.parse().unwrap(),
                },
                ClientAccess::Limited,
                vec![p3, p2, p1],
            ),
        };
        let access = if chain.contains(&denied) {
            ClientAccess::Refused
        } else {
            access
        };
        (client, access)
    }

    /// Every assignment of three header names to the three forwarders of a
    /// chain, that is, every way that they can share header names, resolves
    /// to the user for 3 or more steps, to P1 for 2, and to P2 for 1, whether
    /// the forwarders append to their header or set it. The user wrote
    /// entries into all three headers first.
    #[tokio::test]
    async fn three_forwarders_in_every_assignment_of_header_names_resolve_to_the_user() {
        let [_, p1, p2, p3] = PROXY_CHAIN;
        let mut checked = 0;
        for names in every_assignment_of_three_header_names(PROXY_HEADER_NAMES) {
            let all_apart = names[0] != names[1] && names[1] != names[2] && names[0] != names[2];
            for proxies_set_their_header in [false, true] {
                if proxies_set_their_header && !all_apart {
                    continue;
                }
                let headers = proxy_chain_headers(names, proxies_set_their_header);
                for max_hops in 1..=5 {
                    for denied in ["10.0.0.99", p1, p2, p3] {
                        let mut policy_config = with_rules(&[], &[denied], DefaultAction::Limit);
                        policy_config.access_rules.max_hops = max_hops;
                        policy_config.access_rules.forwarders =
                            [(p3, names[2]), (p2, names[1]), (p1, names[0])]
                                .into_iter()
                                .map(|(address, name)| Forwarder {
                                    network: address.to_string(),
                                    header: Some(ForwarderHeader {
                                        name: name.to_string(),
                                    }),
                                })
                                .collect();
                        let manager = manager(policy_config);
                        let resolution = manager.resolve_client(ip(p3), &headers);
                        let access = manager.check_resolved(&resolution.client);
                        let label = format!(
                            "P1 {} P2 {} P3 {} set {proxies_set_their_header} max-hops {max_hops} \
                             deny {denied}: {headers:?}",
                            names[0], names[1], names[2]
                        );
                        assert_eq!(
                            (resolution.client, access),
                            proxy_chain_goal(max_hops, denied),
                            "{label}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 27 * 20 + 6 * 20);
    }

    fn every_assignment_of_three_header_names(names: [&'static str; 3]) -> Vec<[&'static str; 3]> {
        let mut all = Vec::new();
        for first in names {
            for second in names {
                for third in names {
                    all.push([first, second, third]);
                }
            }
        }
        all
    }

    /// A warning for a forwarder comes once for each reason, then the node
    /// leaves the next ones out, and another forwarder or another reason logs
    /// its own line. The count of the requests still grows.
    #[tokio::test]
    async fn a_warning_for_a_forwarder_and_reason_comes_once_in_an_interval() {
        let manager = manager(with_forwarders(&["10.0.0.5", "10.0.0.6"]));
        let mut logged = Vec::new();
        for (peer, values) in [
            ("10.0.0.5", &[][..]),
            ("10.0.0.5", &[]),
            ("10.0.0.5", &[]),
            ("10.0.0.5", &[&b"not-an-address"[..]]),
            ("10.0.0.5", &[b"not-an-address"]),
            ("10.0.0.6", &[]),
            ("10.0.0.6", &[]),
            ("10.0.0.5", &[b"198.51.100.7, \x80"]),
            ("10.0.0.5", &[b"198.51.100.7, \x80"]),
        ] {
            let (_, warnings) = client_and_warnings(&manager, peer, values);
            logged.push(warnings.len());
        }
        assert_eq!(logged, [1, 0, 0, 1, 0, 1, 0, 1, 0]);
        assert_eq!(naming_no_user(&manager), [5, 0, 2, 0]);
    }

    /// The limiter admits the first warning, leaves out the others of the
    /// interval and counts them, and admits a line after the interval with the
    /// count. A state is for one network and one kind.
    #[test]
    fn the_warning_limiter_counts_what_it_leaves_out() {
        let limiter = WarningLimiter::new();
        let net = |network: &str| network.parse::<IpNet>().unwrap();
        let start = Instant::now();
        let second = Duration::from_secs(1);
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "no_header", start),
            Some(0)
        );
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "no_header", start + second),
            None
        );
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "no_header", start + 59 * second),
            None
        );
        assert_eq!(
            limiter.admit(net("10.0.0.6/32"), "no_header", start + 59 * second),
            Some(0)
        );
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "not_a_user", start + 59 * second),
            Some(0)
        );
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "no_header", start + 60 * second),
            Some(2)
        );
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "no_header", start + 61 * second),
            None
        );
        assert_eq!(
            limiter.admit(net("10.0.0.5/32"), "no_header", start + 120 * second),
            Some(1)
        );
    }

    /// The members of a listed network share one warning for each reason: the
    /// node logs one line for the entry, not one for each member. Another
    /// reason logs its own line.
    #[tokio::test]
    async fn the_members_of_a_listed_network_share_one_warning_for_each_reason() {
        let manager = manager(with_forwarders(&["10.0.0.0/24"]));
        let mut logged = Vec::new();
        for peer in ["10.0.0.5", "10.0.0.6", "10.0.0.7", "10.0.0.6"] {
            logged.push(client_and_warnings(&manager, peer, &[]).1);
        }
        let [first, second, third, fourth] = logged.try_into().unwrap();
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(
            first[0].ends_with(
                "The forwarder 10.0.0.5 sent no x-forwarded-for header. The node takes the \
                 forwarder 10.0.0.5 as the client"
            ),
            "{first:?}"
        );
        assert_eq!(
            [second, third, fourth],
            [Vec::<String>::new(), Vec::new(), Vec::new()]
        );
        let (_, other_reason) = client_and_warnings(&manager, "10.0.0.7", &[b"not-an-address"]);
        assert_eq!(other_reason.len(), 1, "{other_reason:?}");
        assert_eq!(naming_no_user(&manager), [4, 0, 1, 0]);
    }

    /// The first line after a quiet interval says, whole, how many warnings the
    /// node left out. The members of a listed network share the count.
    #[tokio::test]
    async fn the_line_after_an_interval_says_how_many_warnings_the_node_left_out() {
        let manager = manager(with_forwarders(&["10.0.0.0/24"]));
        let rules = manager.rules.load();
        let start = Instant::now();
        let line = |member: &str, seconds: u64| {
            manager.warnings.line_to_log(
                &rules,
                ip(member).unwrap(),
                "no_header",
                &format!("text of {member}"),
                start + Duration::from_secs(seconds),
            )
        };
        assert_eq!(line("10.0.0.5", 0), Some("text of 10.0.0.5".to_string()));
        assert_eq!(line("10.0.0.6", 1), None);
        assert_eq!(line("10.0.0.7", 59), None);
        assert_eq!(
            line("10.0.0.8", 60),
            Some(
                "text of 10.0.0.8. The node left out 2 such warnings since the last such \
                 warning"
                    .to_string()
            )
        );
        assert_eq!(line("10.0.0.5", 61), None);
        // The count is since the last logged line, however long ago that was.
        assert_eq!(
            line("10.0.0.5", 200),
            Some(
                "text of 10.0.0.5. The node left out 1 such warnings since the last such \
                 warning"
                    .to_string()
            )
        );
    }

    /// The node warns at startup when the default action is deny and
    /// forwarders are listed, outside dry run.
    #[tokio::test]
    async fn a_default_deny_with_forwarders_is_warned_about() {
        let warning = |policy_config| {
            startup_warnings(policy_config)
                .into_iter()
                .filter(|line| line.contains("forwarders are listed"))
                .collect::<Vec<_>>()
        };
        let deny = with_rules(&[], &[], DefaultAction::Deny);
        let [line] = warning(add_forwarders(&["10.0.0.5"], deny.clone()))
            .try_into()
            .unwrap();
        assert!(line.contains(DEFAULT_DENY_WARNING), "{line}");
        assert!(
            line.contains("The default action is deny and forwarders are listed"),
            "{line}"
        );
        assert!(warning(deny).is_empty());
        assert!(warning(with_forwarders(&["10.0.0.5"])).is_empty());
        assert!(
            warning(PolicyConfig {
                dry_run: true,
                ..add_forwarders(&["10.0.0.5"], with_rules(&[], &[], DefaultAction::Deny))
            })
            .is_empty()
        );
    }

    /// The note on a deny rule that stops `forwarders`, such as "the forwarder
    /// 10.0.0.5", or "the forwarders 10.0.0.5 and 10.0.1.0/24".
    fn stopped_forwarders_note(deny: &str, forwarders: &str) -> String {
        let (its, it) = if forwarders.starts_with("the forwarder ") {
            ("its", "it")
        } else {
            ("their", "them")
        };
        format!(
            "Outside dry run, the deny rule {deny} stops {forwarders}: the node refuses all \
             {its} requests, and the requests of other forwarders that name {it}."
        )
    }

    /// A deny rule that decides for a listed forwarder stops it and the
    /// chains that hold it. The answer says so, for each forwarder that the
    /// rule decides for as a whole.
    #[tokio::test]
    async fn a_deny_rule_that_holds_a_listed_forwarder_is_noted() {
        let rule = |rule: &str| parse_access_rule(rule).unwrap();
        let stops = |deny: &str, forwarders: &str| stopped_forwarders_note(deny, forwarders);
        let manager = manager(add_forwarders(
            &["10.0.0.5", "10.0.1.0/24", "192.0.2.7"],
            with_rules(&["10.0.0.9"], &[], DefaultAction::Limit),
        ));
        let add = |deny: &str| {
            manager
                .add_rule(AccessRuleAction::Deny, rule(deny))
                .unwrap()
                .notes
        };
        // A rule for a network that holds no forwarder, and one inside the
        // network of a forwarder, which stops only part of it, give no note.
        assert_eq!(add("198.51.100.0/24"), Vec::<String>::new());
        assert_eq!(add("10.0.1.0/25"), Vec::<String>::new());
        assert_eq!(
            add("192.0.2.7"),
            [stops("192.0.2.7/32", "the forwarder 192.0.2.7")]
        );
        assert_eq!(
            add("10.0.0.0/16"),
            [
                "The allow rule 10.0.0.9/32 inside 10.0.0.0/16 still serves its addresses."
                    .to_string(),
                stops("10.0.0.0/16", "the forwarders 10.0.0.5 and 10.0.1.0/24")
            ]
        );
        // A wider deny rule after it decides for none of them.
        assert_eq!(
            add("10.0.0.0/8"),
            ["The allow rule 10.0.0.9/32 inside 10.0.0.0/8 still serves its addresses."]
        );
        // An allow rule for the forwarder before the deny rule keeps it served.
        let manager = self::manager(add_forwarders(
            &["10.0.0.5", "10.0.1.0/24"],
            with_rules(&["10.0.0.5"], &[], DefaultAction::Limit),
        ));
        assert_eq!(
            manager
                .add_rule(AccessRuleAction::Deny, rule("10.0.0.0/8"))
                .unwrap()
                .notes,
            [
                "The allow rule 10.0.0.5/32 inside 10.0.0.0/8 still serves its addresses."
                    .to_string(),
                stops("10.0.0.0/8", "the forwarder 10.0.1.0/24")
            ]
        );
    }

    /// Removing an allow rule that kept a deny rule off a listed forwarder
    /// lets the deny rule stop it. The answer says so for each forwarder that
    /// the removal newly stops, as the answer to a new deny rule does.
    #[tokio::test]
    async fn removing_an_allow_rule_that_kept_a_deny_rule_off_a_listed_forwarder_is_noted() {
        let rule = |rule: &str| parse_access_rule(rule).unwrap();
        let manager = |default| {
            manager(add_forwarders(
                &["10.0.0.5", "10.0.1.0/24", "10.0.2.9"],
                with_rules(
                    &["10.0.0.5", "10.0.1.7", "10.0.2.9", "10.0.3.3"],
                    &["10.0.0.0/8"],
                    default,
                ),
            ))
        };
        let remove = |manager: &ClientAccessManager, allow: &str| {
            manager.remove_rule(AccessRuleAction::Allow, rule(allow))
        };

        let manager_limit = manager(DefaultAction::Limit);
        // An allow rule that no forwarder needs: no note.
        let change = remove(&manager_limit, "10.0.3.3");
        assert_eq!((change.outcome, change.notes), (true, Vec::<String>::new()));
        // The deny rule now stops the forwarder that the allow rule kept.
        let change = remove(&manager_limit, "10.0.0.5");
        assert_eq!(
            (change.outcome, change.notes),
            (
                true,
                vec![stopped_forwarders_note(
                    "10.0.0.0/8",
                    "the forwarder 10.0.0.5"
                )]
            )
        );
        // An allow rule inside the network of a forwarder kept it served too.
        // The forwarders that an earlier removal stopped are not named again.
        let change = remove(&manager_limit, "10.0.1.7");
        assert_eq!(
            (change.outcome, change.notes),
            (
                true,
                vec![stopped_forwarders_note(
                    "10.0.0.0/8",
                    "the forwarder 10.0.1.0/24"
                )]
            )
        );
        // A removal of a rule that is not there, and of a deny rule, give no note.
        let change = remove(&manager_limit, "10.0.9.9");
        assert_eq!(
            (change.outcome, change.notes),
            (false, Vec::<String>::new())
        );
        let change = manager_limit.remove_rule(AccessRuleAction::Deny, rule("10.0.0.0/8"));
        assert_eq!((change.outcome, change.notes), (true, Vec::<String>::new()));

        // The note on the last allow rule comes first.
        let manager_deny = manager(DefaultAction::Deny);
        assert!(remove(&manager_deny, "10.0.3.3").notes.is_empty());
        for (allow, forwarder) in [("10.0.1.7", "10.0.1.0/24"), ("10.0.0.5", "10.0.0.5")] {
            assert_eq!(
                remove(&manager_deny, allow).notes,
                [stopped_forwarders_note(
                    "10.0.0.0/8",
                    &format!("the forwarder {forwarder}")
                )],
                "{allow}"
            );
        }
        assert_eq!(
            remove(&manager_deny, "10.0.2.9").notes,
            [
                NO_ALLOW_RULE_LEFT.to_string(),
                stopped_forwarders_note("10.0.0.0/8", "the forwarder 10.0.2.9"),
            ]
        );

        // Forwarders that one removal stops together are named together.
        let manager = self::manager(add_forwarders(
            &["10.0.1.0/24", "10.0.2.0/24"],
            with_rules(&["10.0.0.0/22"], &["10.0.0.0/8"], DefaultAction::Limit),
        ));
        assert_eq!(
            remove(&manager, "10.0.0.0/22").notes,
            [stopped_forwarders_note(
                "10.0.0.0/8",
                "the forwarders 10.0.1.0/24 and 10.0.2.0/24"
            )]
        );
    }

    /// A long IPv6 allow rule gets no note when an allow rule already decides
    /// for the whole client prefix: no breach can block the prefix then.
    #[tokio::test]
    async fn a_long_ipv6_allow_rule_is_not_noted_when_an_allow_rule_decides_for_the_prefix() {
        let long_rule = parse_access_rule("2001:db8:1:2::7").unwrap();
        for (allow, deny, noted) in [
            (&[][..], &[][..], true),
            // An allow rule for the whole prefix, and for a wider network.
            (&["2001:db8:1:2::/64"][..], &[][..], false),
            (&["2001:db8::/32"][..], &[][..], false),
            // An allow rule for a part of the prefix does not decide for it.
            (&["2001:db8:1:2::/80"][..], &[][..], true),
            // A deny rule for the prefix comes first, so it decides.
            (&[][..], &["2001:db8:1:2::/64"][..], true),
            // A deny rule for a wider network, with the allow rule inside it.
            (&["2001:db8:1:2::/64"][..], &["2001:db8::/32"][..], false),
        ] {
            let manager = manager(PolicyConfig {
                ipv6_prefix_len: 64,
                ..with_rules(allow, deny, DefaultAction::Limit)
            });
            let notes = manager
                .add_rule(AccessRuleAction::Allow, long_rule)
                .unwrap()
                .notes;
            assert_eq!(
                notes.len(),
                usize::from(noted),
                "{allow:?} {deny:?}: {notes:?}"
            );
        }
    }
}
