// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! `iota-tool admin`: commands that call the admin API of a running node.

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use comfy_table::Table;
use iota_config::{Config, NodeConfig, node::default_admin_interface_address};
use iota_traffic_controller::{canonical_access_rules, with_thresholds_clamped};
use iota_types::traffic_control::{
    AccessRuleAction, AccessRuleChangeQuery, AccessRules, BlockedClients, BlocklistQuery,
    DEFAULT_DENY_WARNING, DefaultAction, PolicyConfig, SimulationGasBalances,
    SimulationGasBalancesQuery, TRAFFIC_CONTROL_ACCESS_RULES_ROUTE,
    TRAFFIC_CONTROL_BLOCKLIST_ROUTE, TRAFFIC_CONTROL_CONFIG_ROUTE, TRAFFIC_CONTROL_ROUTE,
    TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE, TrafficControlReconfigParams,
    TrafficControlStatus, UnblockQuery,
};
use reqwest::{Method, StatusCode, Url};
use serde::{Serialize, de::DeserializeOwned};

const SAVE_HINT: &str = "Run `iota-tool admin traffic-control save --config <file>` to write \
    it to the node config.";

/// Call the admin API of a running node.
#[derive(Debug, Parser)]
pub struct AdminCommand {
    /// The admin API of the node: its `admin-interface-address`, such as
    /// `127.0.0.1:1337`, or a URL. Without it, `save` calls the
    /// `admin-interface-address` of its `--config`, and the other commands
    /// call `127.0.0.1:1337`.
    #[arg(long, global = true)]
    admin_url: Option<String>,
    /// Print JSON, for scripts: what the node answers to a read, the settings
    /// in force for `set`, and `{"answer": ...}` for the other changes. `save`
    /// always prints text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: AdminSubcommand,
}

#[derive(Debug, Subcommand)]
enum AdminSubcommand {
    /// Read and change the traffic control of the node.
    #[command(subcommand, name = "traffic-control")]
    TrafficControl(TrafficControlCommand),
}

#[derive(Debug, Subcommand)]
enum TrafficControlCommand {
    /// Show the settings in force.
    Status,
    /// Change settings. A setting left out keeps its value.
    Set(SetArgs),
    /// Show, add and remove access rules.
    #[command(subcommand)]
    AccessRules(AccessRulesCommand),
    /// Show the blocked clients.
    Blocklist {
        /// How many clients to show at most. Without it, the node shows its
        /// default number.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Remove the blocks of a client. Also reset what the spam and error
    /// policies counted for it, and its simulation gas balance, also when it
    /// had no block.
    Unblock {
        /// The IP address or IPv6 prefix to unblock.
        client: String,
    },
    /// Show the clients with the lowest simulation gas balances.
    SimulationGasBalances {
        /// How many clients to show at most. Without it, the node shows its
        /// default number.
        #[arg(long)]
        top: Option<usize>,
    },
    /// Write the settings in force to the `policy-config` of a node config
    /// file, which the node reads at its next start. Shows the change and
    /// asks to confirm it. Refuses a config with which the node would not
    /// start, or in which a setting other than `policy-config` would change.
    /// The file is written again as a whole, so its comments are lost.
    Save {
        /// The node config file. Without `--admin-url`, the settings are read
        /// from the node at its `admin-interface-address`.
        #[arg(long)]
        config: PathBuf,
        /// Write the new config to this file instead, and leave `--config` as
        /// it is, for a config file that cannot be written in place.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Do not ask to confirm.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args, Debug)]
#[group(skip)]
#[command(group(clap::ArgGroup::new("settings").required(true).multiple(true)))]
struct SetArgs {
    /// Sets the request threshold of the spam policy.
    #[arg(long, group = "settings")]
    spam_threshold: Option<u64>,
    /// Sets the request threshold of the error policy.
    #[arg(long, group = "settings")]
    error_threshold: Option<u64>,
    /// Turns dry run on or off. Under dry run the node serves every client.
    #[arg(long, action = ArgAction::Set, group = "settings")]
    dry_run: Option<bool>,
    /// Sets how long the node blocks a client that breaches the spam or error
    /// policy, in seconds. The client is the address that connects to the
    /// node, or a user that a forwarder names.
    #[arg(long, group = "settings")]
    connection_blocklist_ttl_sec: Option<u64>,
    /// Sets how long a client behind a fullnode stays blocked, in seconds.
    #[arg(long, group = "settings")]
    proxy_blocklist_ttl_sec: Option<u64>,
    /// Sets the default action of the access rules. Outside dry run, `deny`
    /// refuses every client that no allow rule names, also each user that a
    /// forwarder names. A request of a forwarder that names no usable user is
    /// a request of the forwarder, and `deny` refuses it too, unless an allow
    /// rule names the forwarder. On a validator, the other nodes that send it
    /// requests need allow rules too.
    #[arg(long, group = "settings")]
    default_action: Option<DefaultActionArg>,
    /// Sets `gas-per-sec` of the simulation gas limit. Turning the limit on
    /// takes this and `--simulation-burst-gas` together.
    #[arg(long, group = "settings")]
    simulation_gas_per_sec: Option<u64>,
    /// Sets `burst-gas` of the simulation gas limit.
    #[arg(long, group = "settings")]
    simulation_burst_gas: Option<u64>,
    /// Sets the threshold of the response-item limit of a `freq-threshold`
    /// spam policy: the items per second that a client may get. Also turns
    /// the limit on, unless `--response-items-enabled false` is given.
    #[arg(long, group = "settings")]
    response_items_threshold: Option<u64>,
    /// Turns the response-item limit on or off. Off keeps the threshold.
    #[arg(long, action = ArgAction::Set, group = "settings")]
    response_items_enabled: Option<bool>,
    /// Sets the threshold of the rendered-field limit of a `freq-threshold`
    /// spam policy: the fields per second that the node may render for a
    /// client. Also turns the limit on, unless `--rendered-fields-enabled
    /// false` is given.
    #[arg(long, group = "settings")]
    rendered_fields_threshold: Option<u64>,
    /// Turns the rendered-field limit on or off. Off keeps the threshold.
    #[arg(long, action = ArgAction::Set, group = "settings")]
    rendered_fields_enabled: Option<bool>,
    /// Do not ask to confirm `--default-action deny`.
    #[arg(long)]
    yes: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DefaultActionArg {
    Limit,
    Deny,
}

impl From<DefaultActionArg> for DefaultAction {
    fn from(action: DefaultActionArg) -> Self {
        match action {
            DefaultActionArg::Limit => Self::Limit,
            DefaultActionArg::Deny => Self::Deny,
        }
    }
}

#[derive(Debug, Subcommand)]
enum AccessRulesCommand {
    /// Show the access rules in the order in which the node checks them.
    List,
    /// Add a rule. The node puts it before the first rule that holds it, or
    /// at the end.
    Add(RuleChange),
    /// Remove a rule.
    Remove(RuleChange),
}

#[derive(Args, Debug)]
struct RuleChange {
    /// What the rule does with the clients it names.
    action: AccessRuleActionArg,
    /// An IP address or a CIDR network.
    network: String,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum AccessRuleActionArg {
    Allow,
    Deny,
}

impl From<AccessRuleActionArg> for AccessRuleAction {
    fn from(action: AccessRuleActionArg) -> Self {
        match action {
            AccessRuleActionArg::Allow => Self::Allow,
            AccessRuleActionArg::Deny => Self::Deny,
        }
    }
}

/// Asks the operator to confirm a change, and returns whether they did.
type AskOperator<'a> = &'a dyn Fn(&str) -> Result<bool>;

/// Where a command prints: `out` for its result, `notes` for what a script
/// does not read.
struct Output<'a> {
    out: &'a mut dyn Write,
    notes: &'a mut dyn Write,
    json: bool,
}

impl AdminCommand {
    pub async fn execute(self) -> Result<()> {
        let confirm = |message: &str| {
            answer_of_operator(inquire::Confirm::new(message).with_default(false).prompt())
        };
        let mut output = Output {
            out: &mut std::io::stdout(),
            notes: &mut std::io::stderr(),
            json: self.json,
        };
        self.run(&mut output, &confirm).await
    }

    async fn run(self, output: &mut Output<'_>, confirm: AskOperator<'_>) -> Result<()> {
        let AdminSubcommand::TrafficControl(command) = self.command;
        let admin_url = match self.admin_url {
            Some(admin_url) => admin_url,
            None => command.default_admin_url()?,
        };
        let admin_api = AdminClient::new(&admin_url)?;
        command.run(&admin_api, output, confirm).await
    }
}

/// The answer of the operator to a question of `inquire`. Escape and Ctrl-C
/// answer no.
fn answer_of_operator(answer: Result<bool, inquire::InquireError>) -> Result<bool> {
    match answer {
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => Ok(false),
        answer => answer.context("cannot ask to confirm; pass --yes to go on without asking"),
    }
}

impl TrafficControlCommand {
    /// The admin API that the command calls without `--admin-url`: the
    /// `admin-interface-address` of the node config of `save`, and the
    /// default admin address of a node for the other commands.
    fn default_admin_url(&self) -> Result<String> {
        let address = match self {
            Self::Save { config, .. } => {
                NodeConfig::load(config)
                    .with_context(|| format!("cannot load the node config {}", config.display()))?
                    .admin_interface_address
            }
            _ => default_admin_interface_address(),
        };
        Ok(address.to_string())
    }

    async fn run(
        self,
        admin_api: &AdminClient,
        output: &mut Output<'_>,
        confirm: AskOperator<'_>,
    ) -> Result<()> {
        match self {
            Self::Status => {
                let answer = admin_api.get(TRAFFIC_CONTROL_ROUTE, &()).await?;
                print_read(answer, TRAFFIC_CONTROL_ROUTE, output, print_status)?;
            }
            Self::Set(args) => {
                let params = TrafficControlReconfigParams {
                    error_threshold: args.error_threshold,
                    spam_threshold: args.spam_threshold,
                    dry_run: args.dry_run,
                    connection_blocklist_ttl_sec: args.connection_blocklist_ttl_sec,
                    proxy_blocklist_ttl_sec: args.proxy_blocklist_ttl_sec,
                    simulation_gas_per_sec: args.simulation_gas_per_sec,
                    simulation_burst_gas: args.simulation_burst_gas,
                    default_action: args.default_action.map(DefaultAction::from),
                    response_items_threshold: args.response_items_threshold,
                    response_items_enabled: args.response_items_enabled,
                    rendered_fields_threshold: args.rendered_fields_threshold,
                    rendered_fields_enabled: args.rendered_fields_enabled,
                };
                if params.default_action == Some(DefaultAction::Deny)
                    && !args.yes
                    && !confirm(&format!("{DEFAULT_DENY_WARNING} Continue?"))?
                {
                    writeln!(output.notes, "Nothing changed.")?;
                    return Ok(());
                }
                // The answer holds the warning for the default action deny, and
                // says how long the change lasts.
                let answer = admin_api
                    .change(Method::POST, TRAFFIC_CONTROL_ROUTE, &params)
                    .await?;
                write!(output.notes, "{answer}")?;
                let answer = admin_api.get(TRAFFIC_CONTROL_ROUTE, &()).await.context(
                    "the node accepted the request, but reading the settings in force \
                     failed; a node of an older version may have ignored the settings it \
                     does not know",
                )?;
                print_read(answer, TRAFFIC_CONTROL_ROUTE, output, print_status)?;
                writeln!(output.notes, "{SAVE_HINT}")?;
            }
            Self::AccessRules(AccessRulesCommand::List) => {
                let answer = admin_api
                    .get(TRAFFIC_CONTROL_ACCESS_RULES_ROUTE, &())
                    .await?;
                print_read(
                    answer,
                    TRAFFIC_CONTROL_ACCESS_RULES_ROUTE,
                    output,
                    print_rules,
                )?;
            }
            Self::AccessRules(AccessRulesCommand::Add(change)) => {
                change_rule(admin_api, Method::POST, change, output).await?;
            }
            Self::AccessRules(AccessRulesCommand::Remove(change)) => {
                change_rule(admin_api, Method::DELETE, change, output).await?;
            }
            Self::Blocklist { limit } => {
                let dry_run = if output.json {
                    false
                } else {
                    let status: TrafficControlStatus = from_answer(
                        admin_api.get(TRAFFIC_CONTROL_ROUTE, &()).await?,
                        TRAFFIC_CONTROL_ROUTE,
                    )?;
                    status.dry_run
                };
                let answer = admin_api
                    .get(TRAFFIC_CONTROL_BLOCKLIST_ROUTE, &BlocklistQuery { limit })
                    .await?;
                print_read(
                    answer,
                    TRAFFIC_CONTROL_BLOCKLIST_ROUTE,
                    output,
                    |blocklist, output| print_blocklist(blocklist, dry_run, output),
                )?;
            }
            Self::Unblock { client } => {
                let answer = admin_api
                    .change(
                        Method::DELETE,
                        TRAFFIC_CONTROL_BLOCKLIST_ROUTE,
                        &UnblockQuery { client },
                    )
                    .await?;
                print_answer(&answer, output)?;
            }
            Self::SimulationGasBalances { top } => {
                let answer = admin_api
                    .get(
                        TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE,
                        &SimulationGasBalancesQuery { top },
                    )
                    .await?;
                print_read(
                    answer,
                    TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE,
                    output,
                    print_gas_balances,
                )?;
            }
            Self::Save {
                config,
                output: output_path,
                yes,
            } => {
                let policy = parse_policy_config_without_loss(
                    admin_api.get(TRAFFIC_CONTROL_CONFIG_ROUTE, &()).await?,
                )?;
                save(
                    &config,
                    output_path.as_deref(),
                    &policy,
                    yes,
                    output.out,
                    confirm,
                )?;
            }
        }
        Ok(())
    }
}

/// Adds the rule of `change` with `POST`, or removes it with `DELETE`.
async fn change_rule(
    admin_api: &AdminClient,
    method: Method,
    change: RuleChange,
    output: &mut Output<'_>,
) -> Result<()> {
    let answer = admin_api
        .change(
            method,
            TRAFFIC_CONTROL_ACCESS_RULES_ROUTE,
            &AccessRuleChangeQuery {
                action: change.action.into(),
                network: change.network,
            },
        )
        .await?;
    print_answer(&answer, output)?;
    writeln!(output.notes, "{SAVE_HINT}")?;
    Ok(())
}

/// Prints `answer`, what the node answers to a read of `path`: as it came with
/// `--json`, otherwise with `print_table` once read as this tool knows it.
fn print_read<T: DeserializeOwned>(
    answer: serde_json::Value,
    path: &str,
    output: &mut Output<'_>,
    print_table: impl FnOnce(&T, &mut Output<'_>) -> Result<()>,
) -> Result<()> {
    if output.json {
        return print_json(&answer, output.out);
    }
    print_table(&from_answer(answer, path)?, output)
}

/// `answer`, what the node answers to a read of `path`, read as this tool knows
/// it.
fn from_answer<T: DeserializeOwned>(answer: serde_json::Value, path: &str) -> Result<T> {
    serde_json::from_value(answer).with_context(|| {
        format!(
            "cannot read the answer of the node to {path}; use the iota-tool of the same \
             version as the node"
        )
    })
}

/// Prints the text the node answers to a change.
fn print_answer(answer: &str, output: &mut Output<'_>) -> Result<()> {
    if output.json {
        return print_json(
            &serde_json::json!({ "answer": answer.trim_end() }),
            output.out,
        );
    }
    write!(output.out, "{answer}")?;
    Ok(())
}

/// `policy`, the `policy-config` the node answers, read as this tool knows it.
/// Fails when this tool reads it differently from what the node holds, such as
/// a setting it does not know.
fn parse_policy_config_without_loss(policy: serde_json::Value) -> Result<PolicyConfig> {
    const OTHER_VERSION: &str = "the node and this iota-tool read the policy-config \
        differently; use the iota-tool of the same version as the node";
    let known: PolicyConfig = serde_json::from_value(policy.clone()).context(OTHER_VERSION)?;
    // Compared as JSON text read again, as the node's answer was, so that a
    // number reads the same on both sides.
    let again: serde_json::Value = serde_json::from_str(&serde_json::to_string(&known)?)?;
    if again != policy {
        bail!(OTHER_VERSION);
    }
    Ok(known)
}

/// Writes `policy`, the `policy-config` the node holds, to the node config
/// file at `path`, once the operator confirmed the change it shows. Keeps the
/// old file next to it, as `<file>.<unix seconds>.bak`. With `output_path`,
/// writes the new config there instead and leaves `path` as it is. Fails
/// when the node would not start with the new config, or would read a
/// setting other than `policy-config` differently. The new file keeps the
/// mode and, where it may, the owner and the group of the old one, with a
/// warning where it cannot, and a symbolic link to the file stays one.
fn save(
    path: &Path,
    output_path: Option<&Path>,
    policy: &PolicyConfig,
    yes: bool,
    out: &mut dyn Write,
    confirm: AskOperator<'_>,
) -> Result<()> {
    let path = &resolve_node_config(path, output_path)?;
    let old = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the node config {}", path.display()))?;
    let Some(change) = PolicyConfigChange::new(path, &old, policy)? else {
        writeln!(out, "The node config already holds the settings in force.")?;
        if let Some(output_path) = output_path {
            write_output(path, output_path, &old, out)?;
        }
        return Ok(());
    };
    let target = output_path.unwrap_or(path);
    change.show(out)?;
    if !yes && !confirm(&format!("Write this change to {}?", target.display()))? {
        writeln!(out, "Nothing written.")?;
        return Ok(());
    }
    if std::fs::read_to_string(path).ok().as_deref() != Some(old.as_str()) {
        bail!(
            "{} changed since it was read; run save again",
            path.display()
        );
    }
    write_saved_config(path, output_path, &change, out)
}

/// The node config file that `path` names, with symbolic links resolved.
/// Fails when `output_path` names the same file.
fn resolve_node_config(path: &Path, output_path: Option<&Path>) -> Result<PathBuf> {
    let path = std::fs::canonicalize(path)
        .with_context(|| format!("cannot read the node config {}", path.display()))?;
    if output_path.is_some_and(|output_path| {
        std::fs::canonicalize(output_path).is_ok_and(|output_path| output_path == path)
    }) {
        bail!("--output names the node config; leave it out to write the config in place");
    }
    Ok(path)
}

/// What `save` changes in the text of a node config.
struct PolicyConfigChange {
    old_config: String,
    new_config: String,
    /// The `policy-config` of the old config as YAML, the default one when
    /// the file has none.
    old_policy_config: String,
    new_policy_config: String,
}

impl PolicyConfigChange {
    /// The change that puts `policy` into `old_config`, the text of the node
    /// config at `path`, or `None` when the config already means the same.
    fn new(path: &Path, old_config: &str, policy: &PolicyConfig) -> Result<Option<Self>> {
        let old_node_config: NodeConfig = serde_yaml::from_str(old_config)
            .with_context(|| format!("cannot load the node config {}", path.display()))?;
        let mut config: serde_yaml::Value = serde_yaml::from_str(old_config)
            .with_context(|| format!("{} is not YAML", path.display()))?;
        let mapping = config
            .as_mapping_mut()
            .with_context(|| format!("{} is not a node config", path.display()))?;
        let key = serde_yaml::Value::from("policy-config");
        if same_policy(old_node_config.policy_config.as_ref(), policy) {
            return Ok(None);
        }
        let policy = serde_yaml::to_value(policy)?;
        let old_policy = match mapping.get(&key) {
            Some(old_policy) => old_policy.clone(),
            None => serde_yaml::to_value(&old_node_config.policy_config)?,
        };
        mapping.insert(key, policy.clone());
        let new_config = serde_yaml::to_string(&config)?;
        check_new_node_config(path, old_config, &old_node_config, &new_config)?;
        Ok(Some(Self {
            old_config: old_config.to_string(),
            new_config,
            old_policy_config: serde_yaml::to_string(&old_policy)?,
            new_policy_config: serde_yaml::to_string(&policy)?,
        }))
    }

    /// Prints the change of the `policy-config`. Prints no other line of the
    /// file, as the config may hold keys.
    fn show(&self, out: &mut dyn Write) -> Result<()> {
        writeln!(out, "The policy-config changes:")?;
        write!(
            out,
            "{}",
            similar::TextDiff::from_lines(&self.old_policy_config, &self.new_policy_config)
                .unified_diff()
                .header("policy-config", "policy-config")
        )?;
        Ok(())
    }
}

/// Fails when the node would not start with `new_config`, or would read a
/// setting other than `policy-config` differently than in `old_config`, which
/// loads as `old_node_config`. Both are texts of the node config at `path`.
fn check_new_node_config(
    path: &Path,
    old_config: &str,
    old_node_config: &NodeConfig,
    new_config: &str,
) -> Result<()> {
    let name = path.display();
    let new_node_config: NodeConfig = serde_yaml::from_str(new_config)
        .with_context(|| format!("the node cannot load the new config of {name}"))?;
    new_node_config.validate().with_context(|| {
        format!(
            "the node would not start with the new config of {name}; check that the admin API \
             is that of the node of this config"
        )
    })?;
    let file: serde_yaml::Mapping = serde_yaml::from_str(old_config)?;
    let old_node_config = serde_yaml::to_value(old_node_config)?;
    let new_node_config = serde_yaml::to_value(new_node_config)?;
    // Only the settings that the file holds: one that it leaves out takes its
    // default in both configs, and some defaults, such as the key pairs, are
    // random.
    for (key, _) in file
        .iter()
        .filter(|(key, _)| key.as_str() != Some("policy-config"))
    {
        if old_node_config.get(key) != new_node_config.get(key) {
            bail!(
                "writing {name} again changes how the node reads {}, not only policy-config; \
                 change the policy-config of the file by hand",
                key.as_str()
                    .map_or_else(|| format!("{key:?}"), str::to_string)
            );
        }
    }
    Ok(())
}

/// Writes the new config of `change` to `output_path`, or, without it, over
/// the node config at `path` after keeping its old config as a backup, and
/// says where it went.
fn write_saved_config(
    path: &Path,
    output_path: Option<&Path>,
    change: &PolicyConfigChange,
    out: &mut dyn Write,
) -> Result<()> {
    let name = path.display();
    match output_path {
        Some(output_path) => write_output(path, output_path, &change.new_config, out)?,
        None => {
            #[cfg(unix)]
            let old_metadata = mode_and_owner(path)?;
            let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let backup = backup(path, &change.old_config, seconds)?;
            if let Err(error) = replace_file_atomically(path, &change.new_config, path) {
                let _ = std::fs::remove_file(&backup);
                return Err(error);
            }
            writeln!(
                out,
                "Wrote {name}, and kept the old file at {}. The node reads it at its next start.",
                backup.display()
            )?;
            #[cfg(unix)]
            warn_of_another_owner_or_group(&old_metadata, path, out)?;
        }
    }
    Ok(())
}

/// Writes `config`, a config for the node config at `path`, to
/// `output_path`, and says where it went.
fn write_output(path: &Path, output_path: &Path, config: &str, out: &mut dyn Write) -> Result<()> {
    replace_file_atomically(output_path, config, path)?;
    writeln!(
        out,
        "Wrote {}. Move it over {} for the node to read it at its next start.",
        output_path.display(),
        path.display()
    )?;
    #[cfg(unix)]
    warn_of_another_owner_or_group(&mode_and_owner(path)?, output_path, out)?;
    Ok(())
}

/// Whether `old`, the `policy-config` that the node loads from a config
/// file, means the same as `policy`. Access rules that mean the same, such as
/// `203.0.113.7` and `203.0.113.7/32`, count as the same, and so do thresholds
/// that the node clamps to the same value.
fn same_policy(old: Option<&PolicyConfig>, policy: &PolicyConfig) -> bool {
    let Some(old) = old else {
        return false;
    };
    let as_the_node_holds_it = |policy: &PolicyConfig| {
        let mut policy = with_thresholds_clamped(policy);
        policy.access_rules = canonical_access_rules(&policy.access_rules).ok()?;
        serde_yaml::to_value(policy).ok()
    };
    as_the_node_holds_it(old).is_some_and(|old| as_the_node_holds_it(policy) == Some(old))
}

/// Writes `old`, the contents of `path`, to a new file next to it,
/// `<file>.<seconds>.bak`, or `<file>.<seconds>.<n>.bak` when that name is
/// taken, with the mode and, where it may, the owner of `path`. Returns its
/// path.
fn backup(path: &Path, old: &str, seconds: u64) -> Result<PathBuf> {
    let metadata = mode_and_owner(path)?;
    let mut n = 0;
    loop {
        let mut name = OsString::from(path.as_os_str());
        match n {
            0 => name.push(format!(".{seconds}.bak")),
            n => name.push(format!(".{seconds}.{n}.bak")),
        }
        let backup = PathBuf::from(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        // Created readable by its owner only, as the config may hold keys.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&backup) {
            Ok(mut file) => {
                let write_result = copy_mode_and_owner(&file, &metadata)
                    .and_then(|()| file.write_all(old.as_bytes()))
                    .and_then(|()| file.sync_all());
                if let Err(err) = write_result {
                    let _ = std::fs::remove_file(&backup);
                    return Err(err)
                        .with_context(|| format!("cannot keep a backup at {}", backup.display()));
                }
                return Ok(backup);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot keep a backup at {}", backup.display()));
            }
        }
    }
}

/// The metadata of `path`, which holds its mode and owner.
fn mode_and_owner(path: &Path) -> Result<std::fs::Metadata> {
    std::fs::metadata(path)
        .with_context(|| format!("cannot read the mode and owner of {}", path.display()))
}

/// Gives `file` the mode and, where it may, the owner and the group of the
/// file `metadata` describes.
fn copy_mode_and_owner(file: &File, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    file.set_permissions(metadata.permissions())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        set_owner_and_group_or_only_group(metadata.uid(), metadata.gid(), &|uid, gid| {
            std::os::unix::fs::fchown(file, uid, gid)
        });
    }
    Ok(())
}

/// Sets the owner `uid` and the group `gid` of a file with `chown`, or only
/// its group where the owner cannot be set.
#[cfg(unix)]
fn set_owner_and_group_or_only_group(
    uid: u32,
    gid: u32,
    chown: &dyn Fn(Option<u32>, Option<u32>) -> std::io::Result<()>,
) {
    // Only root may give a file away, but the owner of a file may give it a
    // group that they are in.
    if chown(Some(uid), Some(gid)).is_err() {
        let _ = chown(None, Some(gid));
    }
}

/// Warns when `target`, a config written for the node, has another owner or
/// group than the old node config, which `old_metadata` describes, as the
/// node may then not read it.
#[cfg(unix)]
fn warn_of_another_owner_or_group(
    old_metadata: &std::fs::Metadata,
    target: &Path,
    out: &mut dyn Write,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let new_metadata = mode_and_owner(target)?;
    let old = (old_metadata.uid(), old_metadata.gid());
    let new = (new_metadata.uid(), new_metadata.gid());
    if new != old {
        writeln!(
            out,
            "Warning: {} has the owner and group {}:{}, but the old config had {}:{}; check \
             that the node can read it.",
            target.display(),
            new.0,
            new.1,
            old.0,
            old.1
        )?;
    }
    Ok(())
}

/// Writes `contents` to `target` with the mode and, where it may, the owner of
/// `mode_and_owner_of`. The contents go to a file of their own next to
/// `target` first, which is then moved over it, so that a failed write leaves
/// `target` as it was.
fn replace_file_atomically(target: &Path, contents: &str, mode_and_owner_of: &Path) -> Result<()> {
    let folder = match target.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let failed = || format!("cannot write {}", target.display());
    // Created readable by its owner only, so that no one else reads the
    // config before its mode is set.
    let mut file = tempfile::NamedTempFile::new_in(folder).with_context(failed)?;
    copy_mode_and_owner(file.as_file(), &mode_and_owner(mode_and_owner_of)?)
        .with_context(failed)?;
    file.write_all(contents.as_bytes())
        .and_then(|()| file.as_file().sync_all())
        .with_context(failed)?;
    file.persist(target)
        .map_err(|err| err.error)
        .with_context(failed)?;
    // The move lasts through a crash only once the folder is on disk too. The
    // file is written by now, so a folder that cannot be synced fails nothing.
    #[cfg(unix)]
    let _ = File::open(folder).and_then(|folder| folder.sync_all());
    Ok(())
}

/// The admin API of a node.
struct AdminClient {
    http: reqwest::Client,
    url: Url,
}

impl AdminClient {
    /// `url` is a URL, or an address such as `127.0.0.1:1337`.
    fn new(url: &str) -> Result<Self> {
        /// How long to wait for the admin API to accept a connection.
        const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
        /// How long to wait for the whole answer of the admin API.
        const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
        let with_scheme = if url.contains("://") {
            url.to_string()
        } else {
            format!("http://{url}")
        };
        let url = Url::parse(&with_scheme)
            .with_context(|| format!("{url:?} is not an address or a URL of the admin API"))?;
        // The workspace builds `reqwest` without a crypto provider, and a client
        // cannot be built without one. Another may be installed already.
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            url,
        })
    }

    fn no_answer(&self) -> String {
        format!(
            "the admin API at {} did not answer in time, or cannot be reached",
            self.url
        )
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.url.as_str().trim_end_matches('/'))
    }

    /// Reads the JSON that the node answers to a read of `path`.
    async fn get(&self, path: &str, query: &impl Serialize) -> Result<serde_json::Value> {
        let response = self
            .http
            .get(self.url(path))
            .query(query)
            .send()
            .await
            .with_context(|| self.no_answer())?;
        let response = require_success(response).await?;
        response.json().await.with_context(|| {
            format!(
                "cannot read the answer of the node to {path}; use the iota-tool of the same \
                     version as the node"
            )
        })
    }

    /// Sends a change with `method`, and returns what the node answers.
    async fn change(&self, method: Method, path: &str, query: &impl Serialize) -> Result<String> {
        let response = self
            .http
            .request(method, self.url(path))
            .query(query)
            .send()
            .await
            .with_context(|| self.no_answer())?;
        require_success(response)
            .await?
            .text()
            .await
            .with_context(|| {
                format!("the node made the change, but reading its answer to {path} failed")
            })
    }
}

/// Fails with what the node answers when it refuses a request.
async fn require_success(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    if matches!(
        status,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
    ) {
        bail!(
            "the node answered {status}; a node of a version without this admin route answers \
             so, or `--admin-url` is not the admin API of a node"
        );
    }
    bail!("the node answered {status}: {}", body.trim_end())
}

fn print_json(value: &impl Serialize, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "{}", serde_json::to_string_pretty(value)?)?;
    Ok(())
}

fn value_or_dash(value: Option<impl ToString>) -> String {
    value.map_or_else(|| "-".to_string(), |value| value.to_string())
}

/// The threshold of a spam or error policy, or `off` for a policy that is
/// off.
fn threshold_or_off(threshold: Option<u64>) -> String {
    threshold.map_or_else(|| "off".to_string(), |threshold| threshold.to_string())
}

fn print_status(status: &TrafficControlStatus, output: &mut Output<'_>) -> Result<()> {
    let mut table = Table::new();
    table.set_header(["Setting", "Value"]);
    for (setting, value) in [
        ("spam threshold", threshold_or_off(status.spam_threshold)),
        (
            "response items threshold",
            value_or_dash(status.response_items_threshold),
        ),
        (
            "response items enabled",
            value_or_dash(status.response_items_enabled),
        ),
        (
            "rendered fields threshold",
            value_or_dash(status.rendered_fields_threshold),
        ),
        (
            "rendered fields enabled",
            value_or_dash(status.rendered_fields_enabled),
        ),
        ("error threshold", threshold_or_off(status.error_threshold)),
        ("dry run", status.dry_run.to_string()),
        (
            "connection blocklist TTL (s)",
            status.connection_blocklist_ttl_sec.to_string(),
        ),
        (
            "proxy blocklist TTL (s)",
            status.proxy_blocklist_ttl_sec.to_string(),
        ),
        ("default action", default_action(status.default_action)),
        ("allow rules", status.allow_rules.to_string()),
        ("deny rules", status.deny_rules.to_string()),
        ("blocked clients", status.blocked_clients.to_string()),
        (
            "simulation gas per sec",
            value_or_dash(
                status
                    .simulation_gas_limit
                    .as_ref()
                    .map(|limit| limit.gas_per_sec),
            ),
        ),
        (
            "simulation burst gas",
            value_or_dash(
                status
                    .simulation_gas_limit
                    .as_ref()
                    .map(|limit| limit.burst_gas),
            ),
        ),
    ] {
        table.add_row([setting.to_string(), value]);
    }
    writeln!(output.out, "{table}")?;
    Ok(())
}

fn default_action(action: DefaultAction) -> String {
    match action {
        DefaultAction::Limit => "limit",
        DefaultAction::Deny => "deny",
    }
    .to_string()
}

fn print_rules(rules: &AccessRules, output: &mut Output<'_>) -> Result<()> {
    let mut table = Table::new();
    table.set_header(["#", "Action", "Network"]);
    for (position, rule) in rules.rules.iter().enumerate() {
        table.add_row([
            (position + 1).to_string(),
            rule.action.to_string(),
            rule.network.clone(),
        ]);
    }
    writeln!(output.out, "{table}")?;
    if !rules.forwarders.is_empty() {
        let forwarders = rules
            .forwarders
            .iter()
            .map(|forwarder| {
                let header = forwarder.header_or_default();
                format!("{} ({})", forwarder.network, header.name)
            })
            .collect::<Vec<_>>();
        writeln!(output.out, "Forwarders: {}", forwarders.join(", "))?;
    }
    writeln!(output.out, "Max hops: {}", rules.max_hops)?;
    writeln!(
        output.out,
        "Default action: {}",
        default_action(rules.default)
    )?;
    Ok(())
}

fn blocklist_table(blocklist: &BlockedClients) -> Table {
    let mut table = Table::new();
    table.set_header(["Client", "Through a fullnode", "Reason", "Seconds left"]);
    for block in &blocklist.clients {
        table.add_row([
            block.client.clone(),
            block.proxied.to_string(),
            block.reason.to_string(),
            block.seconds_left.to_string(),
        ]);
    }
    table
}

/// Prints `blocklist` as a table that starts with a line on dry run when
/// `dry_run` is set.
fn print_blocklist(
    blocklist: &BlockedClients,
    dry_run: bool,
    output: &mut Output<'_>,
) -> Result<()> {
    if dry_run {
        writeln!(output.out, "Dry run is on: the node serves these clients")?;
    }
    writeln!(output.out, "{}", blocklist_table(blocklist))?;
    if blocklist.omitted > 0 {
        writeln!(
            output.out,
            "{} more blocked clients not shown.",
            blocklist.omitted
        )?;
    }
    Ok(())
}

fn print_gas_balances(balances: &SimulationGasBalances, output: &mut Output<'_>) -> Result<()> {
    let mut table = Table::new();
    table.set_header(["Client", "Simulation gas balance"]);
    for balance in &balances.balances {
        table.add_row([balance.client.clone(), balance.gas.to_string()]);
    }
    writeln!(output.out, "{table}")?;
    if balances.omitted > 0 {
        writeln!(
            output.out,
            "{} more gas balances not shown.",
            balances.omitted
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
    };

    use axum::{
        Router,
        extract::{Request, State},
        middleware::{self, Next},
        response::Response,
        routing::{get, post},
    };
    use iota_core::authority::{AuthorityState, test_authority_builder::TestAuthorityBuilder};
    use iota_node::admin::traffic_control_router;
    use iota_types::traffic_control::{
        AccessRule, ClientGasBalance, DEFAULT_DENY_WARNING, Forwarder, ForwarderHeader, PolicyType,
        SimulationGasLimitConfig, SimulationGasLimitStatus, Weight,
    };

    use super::*;

    /// The requests the admin server got, as `<method> <path>?<query>`.
    type Requests = Arc<Mutex<Vec<String>>>;

    /// How the node ends its answer to a traffic control change.
    const UNTIL_RESTART: &str = "The change lasts until the node restarts.\n";

    const FULLNODE_CONFIG_TEMPLATE: &str =
        include_str!("../../iota-config/data/fullnode-template.yaml");

    fn rule(action: AccessRuleAction, network: &str) -> AccessRule {
        AccessRule {
            action,
            network: network.to_string(),
        }
    }

    fn policy() -> PolicyConfig {
        PolicyConfig {
            dry_run: false,
            access_rules: AccessRules {
                rules: vec![rule(AccessRuleAction::Allow, "198.51.100.0/24")],
                ..Default::default()
            },
            ..PolicyConfig::default_dos_protection_policy()
        }
    }

    /// `policy()` with a spam policy that blocks a client at its first tally.
    fn blocking_policy() -> PolicyConfig {
        PolicyConfig {
            spam_policy_type: PolicyType::TestNConnIP(1),
            spam_sample_rate: Weight::one(),
            ..policy()
        }
    }

    /// The traffic control routes of a node, served on a free port of the
    /// loopback address.
    struct AdminServer {
        url: String,
        state: Arc<AuthorityState>,
        requests: Requests,
    }

    impl AdminServer {
        /// Blocks `client` by a breach of the spam policy, as a request of the
        /// client that the node tallies does. The node must run
        /// `blocking_policy()`.
        fn block_by_breach(&self, client: &str) {
            self.state
                .traffic_controller
                .clone()
                .unwrap()
                .check(&Some(client.parse().unwrap()), &None)
                .expect("the node serves the client")
                .tally(Weight::one(), None);
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }

        fn status(&self) -> TrafficControlStatus {
            self.state.traffic_control_status().unwrap()
        }
    }

    async fn record_request(
        State(requests): State<Requests>,
        request: Request,
        next: Next,
    ) -> Response {
        requests.lock().unwrap().push(format!(
            "{} {}?{}",
            request.method(),
            request.uri().path(),
            request.uri().query().unwrap_or_default()
        ));
        next.run(request).await
    }

    /// Starts the real traffic control routes of a validator that runs
    /// `policy_config`, with one more route, `/text`, that answers text that
    /// is not JSON.
    async fn start_admin_server(policy_config: PolicyConfig) -> AdminServer {
        let state = TestAuthorityBuilder::new()
            .with_policy_config(policy_config)
            .build()
            .await;
        serve_traffic_control_routes(state).await
    }

    /// As [`start_admin_server`], for a fullnode.
    async fn start_fullnode_admin_server(policy_config: PolicyConfig) -> AdminServer {
        let state = TestAuthorityBuilder::new()
            .with_policy_config(policy_config)
            .as_fullnode()
            .build()
            .await;
        serve_traffic_control_routes(state).await
    }

    /// Serves the real traffic control routes of `state`, with one more
    /// route, `/text`, that answers text that is not JSON.
    async fn serve_traffic_control_routes(state: Arc<AuthorityState>) -> AdminServer {
        let requests = Requests::default();
        let router = traffic_control_router(state.clone())
            .route("/text", get(|| async { "not JSON" }))
            .layer(middleware::from_fn_with_state(
                requests.clone(),
                record_request,
            ));
        AdminServer {
            url: serve_on_a_free_port(router).await,
            state,
            requests,
        }
    }

    /// Serves `router` on a free port of the loopback address, and returns
    /// its URL.
    async fn serve_on_a_free_port(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        url
    }

    /// What a command printed: its result, and its notes.
    struct Printed {
        out: String,
        notes: String,
    }

    /// Runs `iota-tool admin` with `args` against `url`, and fails the test
    /// if the command asks to confirm.
    async fn run(url: &str, args: &[&str]) -> Result<Printed> {
        run_asking(url, args, &|question: &str| {
            panic!("the command asked {question:?}")
        })
        .await
    }

    /// Runs `iota-tool admin` with `args` against `url`, and confirms what
    /// the command asks.
    async fn run_confirming(url: &str, args: &[&str]) -> Result<Printed> {
        run_asking(url, args, &|_: &str| Ok(true)).await
    }

    /// Runs `iota-tool admin` with `args` against `url`, and declines what
    /// the command asks.
    async fn run_declining(url: &str, args: &[&str]) -> Result<Printed> {
        run_asking(url, args, &|_: &str| Ok(false)).await
    }

    async fn run_asking(url: &str, args: &[&str], confirm: AskOperator<'_>) -> Result<Printed> {
        let mut argv = vec!["--admin-url", url];
        argv.extend_from_slice(args);
        run_admin_command(&argv, confirm).await
    }

    /// Runs `iota-tool admin` with `args`, and answers what the command asks
    /// with `confirm`.
    async fn run_admin_command(args: &[&str], confirm: AskOperator<'_>) -> Result<Printed> {
        let mut argv = vec!["admin"];
        argv.extend_from_slice(args);
        let command = AdminCommand::try_parse_from(argv)?;
        let (mut out, mut notes) = (Vec::new(), Vec::new());
        let json = command.json;
        let mut output = Output {
            out: &mut out,
            notes: &mut notes,
            json,
        };
        command.run(&mut output, confirm).await?;
        Ok(Printed {
            out: String::from_utf8(out)?,
            notes: String::from_utf8(notes)?,
        })
    }

    #[tokio::test]
    async fn set_sends_only_the_given_settings_and_prints_the_result() {
        let node = start_admin_server(policy()).await;
        let printed = run(
            &node.url,
            &[
                "traffic-control",
                "set",
                "--spam-threshold",
                "500",
                "--dry-run",
                "true",
                "--proxy-blocklist-ttl-sec",
                "62",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            node.requests(),
            [
                "POST /traffic-control?spam_threshold=500&dry_run=true&proxy_blocklist_ttl_sec=62",
                "GET /traffic-control?",
            ]
        );
        let status = node.status();
        assert_eq!(status.spam_threshold, Some(500));
        assert!(status.dry_run);
        assert_eq!(status.proxy_blocklist_ttl_sec, 62);
        assert!(printed.out.contains("spam threshold"), "{}", printed.out);
        assert!(
            printed.out.contains("proxy blocklist TTL (s)"),
            "{}",
            printed.out
        );
        assert!(
            printed
                .notes
                .starts_with("Traffic control configured with:\n"),
            "{}",
            printed.notes
        );
        assert!(
            printed
                .notes
                .ends_with(&format!("{UNTIL_RESTART}{SAVE_HINT}\n")),
            "{}",
            printed.notes
        );
    }

    #[tokio::test]
    async fn set_passes_each_setting_to_the_node() {
        let node = start_fullnode_admin_server(policy()).await;
        run(
            &node.url,
            &[
                "traffic-control",
                "set",
                "--spam-threshold",
                "501",
                "--error-threshold",
                "51",
                "--dry-run",
                "true",
                "--connection-blocklist-ttl-sec",
                "61",
                "--proxy-blocklist-ttl-sec",
                "62",
                "--default-action",
                "deny",
                "--response-items-threshold",
                "1001",
                "--response-items-enabled",
                "false",
                "--rendered-fields-threshold",
                "1002",
                "--rendered-fields-enabled",
                "true",
                "--yes",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            node.status(),
            TrafficControlStatus {
                error_threshold: Some(51),
                spam_threshold: Some(501),
                dry_run: true,
                connection_blocklist_ttl_sec: 61,
                proxy_blocklist_ttl_sec: 62,
                default_action: DefaultAction::Deny,
                allow_rules: 1,
                deny_rules: 0,
                blocked_clients: 0,
                simulation_gas_limit: None,
                response_items_threshold: Some(1001),
                response_items_enabled: Some(false),
                rendered_fields_threshold: Some(1002),
                rendered_fields_enabled: Some(true),
            }
        );

        // A validator refuses the simulation gas settings and the response
        // limits, so these requests show how set passes them.
        let validator = start_admin_server(policy()).await;
        for (settings, query, refusal) in [
            (
                [
                    "--simulation-gas-per-sec",
                    "1000001",
                    "--simulation-burst-gas",
                    "20000001",
                ]
                .as_slice(),
                "simulation_gas_per_sec=1000001&simulation_burst_gas=20000001",
                "validators serve no simulations",
            ),
            (
                ["--response-items-threshold", "1001"].as_slice(),
                "response_items_threshold=1001",
                "validators serve none of the reads that these limits count",
            ),
        ] {
            let args = [["traffic-control", "set"].as_slice(), settings].concat();
            let error = run(&validator.url, &args).await.err().unwrap().to_string();
            assert!(
                error.starts_with("the node answered 400 Bad Request: "),
                "{error}"
            );
            assert!(error.contains(refusal), "{error}");
            assert_eq!(
                validator.requests().last().unwrap(),
                &format!("POST /traffic-control?{query}")
            );
        }
        let status = validator.status();
        assert_eq!(
            (status.simulation_gas_limit, status.response_items_threshold),
            (None, None)
        );
    }

    #[tokio::test]
    async fn set_against_an_older_node_says_that_it_may_have_ignored_settings() {
        // A node of a version without `GET /traffic-control` answers the change
        // with success, and ignores the settings it does not know.
        let url = serve_on_a_free_port(Router::new().route(
            TRAFFIC_CONTROL_ROUTE,
            post(|| async { "Traffic control configured with:\n" }),
        ))
        .await;
        let error = run(
            &url,
            &["traffic-control", "set", "--default-action", "limit"],
        )
        .await
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .contains("may have ignored the settings it does not know"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn set_takes_at_least_one_setting() {
        let node = start_admin_server(policy()).await;
        assert!(run(&node.url, &["traffic-control", "set"]).await.is_err());
        assert!(
            run(&node.url, &["traffic-control", "set", "--yes"])
                .await
                .is_err()
        );
        assert!(node.requests().is_empty());
    }

    #[tokio::test]
    async fn json_prints_only_json() {
        let node = start_admin_server(policy()).await;
        let printed = run(
            &node.url,
            &[
                "--json",
                "traffic-control",
                "set",
                "--spam-threshold",
                "500",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<TrafficControlStatus>(&printed.out).unwrap(),
            node.status()
        );
        assert!(
            printed
                .notes
                .starts_with("Traffic control configured with:\n"),
            "{}",
            printed.notes
        );

        let printed = run(
            &node.url,
            &["--json", "traffic-control", "unblock", "203.0.113.9"],
        )
        .await
        .unwrap();
        let printed: serde_json::Value = serde_json::from_str(&printed.out).unwrap();
        let printed = printed.as_object().unwrap();
        assert_eq!(printed.len(), 1, "{printed:?}");
        assert!(
            printed["answer"]
                .as_str()
                .unwrap()
                .ends_with(UNTIL_RESTART.trim_end()),
            "{printed:?}"
        );
    }

    #[tokio::test]
    async fn the_default_action_deny_shows_the_warning_and_takes_a_confirmation() {
        let node = start_admin_server(policy()).await;
        let args = ["traffic-control", "set", "--default-action", "deny"];
        let questions = Mutex::new(Vec::new());
        let printed = run_asking(&node.url, &args, &|question: &str| {
            questions.lock().unwrap().push(question.to_string());
            Ok(false)
        })
        .await
        .unwrap();
        assert_eq!(printed.notes, "Nothing changed.\n");
        assert!(node.requests().is_empty());
        assert_eq!(node.status().default_action, DefaultAction::Limit);
        let [question] = questions.into_inner().unwrap().try_into().unwrap();
        assert_eq!(question, format!("{DEFAULT_DENY_WARNING} Continue?"));

        let warning = format!("Warning: {DEFAULT_DENY_WARNING}\n");
        let printed = run_confirming(&node.url, &args).await.unwrap();
        assert!(printed.notes.contains(&warning), "{}", printed.notes);
        assert_eq!(node.status().default_action, DefaultAction::Deny);
        let mut with_yes = args.to_vec();
        with_yes.push("--yes");
        let printed = run(&node.url, &with_yes).await.unwrap();
        assert!(printed.notes.contains(&warning), "{}", printed.notes);
        let posts = node
            .requests()
            .into_iter()
            .filter(|request| request.starts_with("POST"))
            .collect::<Vec<_>>();
        assert_eq!(posts, ["POST /traffic-control?default_action=deny"; 2]);
    }

    #[tokio::test]
    async fn rule_and_unblock_commands_send_their_queries() {
        let node = start_admin_server(policy()).await;
        let printed = run(
            &node.url,
            &[
                "traffic-control",
                "access-rules",
                "add",
                "allow",
                "203.0.113.0/24",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            printed.out,
            format!("Added allow 203.0.113.0/24 at the end of the rules.\n{UNTIL_RESTART}")
        );
        assert_eq!(printed.notes, format!("{SAVE_HINT}\n"));
        let printed = run(
            &node.url,
            &[
                "traffic-control",
                "access-rules",
                "remove",
                "deny",
                "192.0.2.0/24",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            printed.out,
            format!("The rules do not hold deny 192.0.2.0/24.\n{UNTIL_RESTART}")
        );
        assert_eq!(printed.notes, format!("{SAVE_HINT}\n"));
        assert_eq!(
            node.state.traffic_control_access_rules().unwrap().rules,
            [
                rule(AccessRuleAction::Allow, "198.51.100.0/24"),
                rule(AccessRuleAction::Allow, "203.0.113.0/24"),
            ]
        );
        // A block is not part of the config, so there is nothing to save.
        let printed = run(&node.url, &["traffic-control", "unblock", "203.0.113.9"])
            .await
            .unwrap();
        assert!(printed.out.ends_with(UNTIL_RESTART), "{}", printed.out);
        assert_eq!(printed.notes, "");
        assert_eq!(
            node.requests(),
            [
                "POST /traffic-control/access-rules?action=allow&network=203.0.113.0%2F24",
                "DELETE /traffic-control/access-rules?action=deny&network=192.0.2.0%2F24",
                "DELETE /traffic-control/blocklist?client=203.0.113.9",
            ]
        );
    }

    #[tokio::test]
    async fn access_rules_add_prints_the_refusal_of_the_same_network_with_the_other_action() {
        let node = start_admin_server(policy()).await;
        let error = run(
            &node.url,
            &[
                "traffic-control",
                "access-rules",
                "add",
                "deny",
                "198.51.100.0/24",
            ],
        )
        .await
        .err()
        .unwrap()
        .to_string();
        assert!(
            error.starts_with("the node answered 400 Bad Request: "),
            "{error}"
        );
        assert!(
            error.contains(
                "Cannot add deny 198.51.100.0/24: the rules hold allow 198.51.100.0/24. Remove \
                 it first."
            ),
            "{error}"
        );
        let rules = node.state.traffic_control_access_rules().unwrap();
        assert_eq!(
            rules.rules,
            [rule(AccessRuleAction::Allow, "198.51.100.0/24")]
        );
    }

    #[tokio::test]
    async fn a_refusal_of_the_node_is_an_error_with_its_answer() {
        let node = start_admin_server(policy()).await;
        let error = run(
            &node.url,
            &[
                "traffic-control",
                "set",
                "--connection-blocklist-ttl-sec",
                "99999999",
            ],
        )
        .await
        .err()
        .unwrap();
        assert!(
            error.to_string().starts_with(
                "the node answered 400 Bad Request: Invalid admin request: The connection \
                 blocklist TTL 99999999 exceeds the maximum of "
            ),
            "{error}"
        );
        let missing = AdminClient::new(&node.url)
            .unwrap()
            .get("/no-such-route", &())
            .await
            .unwrap_err();
        assert!(
            missing
                .to_string()
                .ends_with("answers so, or `--admin-url` is not the admin API of a node"),
            "{missing}"
        );
        let text = AdminClient::new(&node.url)
            .unwrap()
            .get("/text", &())
            .await
            .unwrap_err();
        assert_eq!(
            text.to_string(),
            "cannot read the answer of the node to /text; use the iota-tool of the same version \
             as the node"
        );
        // Nothing listens on port 1.
        let down = AdminClient::new("127.0.0.1:1")
            .unwrap()
            .get("/traffic-control", &())
            .await
            .unwrap_err();
        assert!(down.to_string().contains("cannot be reached"), "{down}");
    }

    #[tokio::test]
    async fn a_change_whose_answer_breaks_off_says_that_the_node_made_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Answers with success, then closes the connection before the end of
        // the announced body.
        tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = connection.read(&mut request).await.unwrap();
            connection
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nUnblocked")
                .await
                .unwrap();
        });
        let error = run(&url, &["traffic-control", "unblock", "203.0.113.9"])
            .await
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .starts_with("the node made the change, but reading its answer"),
            "{error:#}"
        );
    }

    #[test]
    fn there_is_no_command_to_block_a_client() {
        let error = AdminCommand::try_parse_from([
            "admin",
            "traffic-control",
            "block",
            "203.0.113.9",
            "--ttl",
            "60",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn the_admin_url_is_by_default_the_default_admin_address_of_a_node() {
        let command = AdminCommand::try_parse_from(["admin", "traffic-control", "status"]).unwrap();
        assert_eq!(command.admin_url, None);
        let AdminSubcommand::TrafficControl(command) = command.command;
        assert_eq!(
            command.default_admin_url().unwrap(),
            default_admin_interface_address().to_string()
        );
    }

    #[tokio::test]
    async fn the_admin_url_may_be_an_address() {
        let node = start_admin_server(policy()).await;
        let address = node.url.trim_start_matches("http://");
        run(address, &["traffic-control", "status"]).await.unwrap();
        assert_eq!(node.requests(), ["GET /traffic-control?"]);
        let error = AdminClient::new("http://[not an address").err().unwrap();
        assert!(error.to_string().contains("is not an address"), "{error}");
    }

    #[tokio::test]
    async fn listings_send_their_queries() {
        let node = start_admin_server(policy()).await;
        run(
            &node.url,
            &["traffic-control", "blocklist", "--limit", "100"],
        )
        .await
        .unwrap();
        let out = run(
            &node.url,
            &["traffic-control", "simulation-gas-balances", "--top", "5"],
        )
        .await
        .unwrap()
        .out;
        assert!(out.contains("Simulation gas balance"), "{out}");
        run(&node.url, &["traffic-control", "simulation-gas-balances"])
            .await
            .unwrap();
        assert_eq!(
            node.requests(),
            [
                "GET /traffic-control?",
                "GET /traffic-control/blocklist?limit=100",
                "GET /traffic-control/simulation-gas-balances?top=5",
                "GET /traffic-control/simulation-gas-balances?",
            ]
        );
    }

    #[tokio::test]
    async fn listings_print_as_tables_or_json() {
        let mut policy_config = blocking_policy();
        policy_config.access_rules.forwarders = vec![
            Forwarder::new("10.0.0.5"),
            Forwarder {
                network: "10.0.1.0/24".to_string(),
                header: Some(ForwarderHeader {
                    name: "x-real-ip".to_string(),
                }),
            },
        ];
        let node = start_admin_server(policy_config).await;
        for client in ["203.0.113.9", "203.0.113.10", "203.0.113.11"] {
            node.block_by_breach(client);
        }
        let out = run(&node.url, &["traffic-control", "blocklist", "--limit", "1"])
            .await
            .unwrap()
            .out;
        assert!(out.contains("spam"), "{out}");
        assert!(
            out.ends_with("2 more blocked clients not shown.\n"),
            "{out}"
        );

        let out = run(&node.url, &["traffic-control", "status"])
            .await
            .unwrap()
            .out;
        assert!(out.contains("default action"), "{out}");
        assert!(out.contains("simulation burst gas"), "{out}");
        let out = run(&node.url, &["--json", "traffic-control", "status"])
            .await
            .unwrap()
            .out;
        assert_eq!(
            serde_json::from_str::<TrafficControlStatus>(&out).unwrap(),
            node.status()
        );

        let out = run(&node.url, &["traffic-control", "access-rules", "list"])
            .await
            .unwrap()
            .out;
        assert_eq!(
            row_cells(&out, "1"),
            ["1", "allow", "198.51.100.0/24"],
            "{out}"
        );
        assert!(
            out.ends_with(
                "Forwarders: 10.0.0.5/32 (x-forwarded-for), 10.0.1.0/24 (x-real-ip)\nMax hops: \
                 5\nDefault action: limit\n"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn listings_print_what_the_node_answers_as_json() {
        let node = start_admin_server(blocking_policy()).await;
        node.block_by_breach("203.0.113.9");
        let json = |args: &'static [&'static str]| {
            let url = node.url.clone();
            async move {
                let mut with_json = vec!["--json"];
                with_json.extend_from_slice(args);
                run(&url, &with_json).await.unwrap().out
            }
        };

        let out = json(&["traffic-control", "access-rules", "list"]).await;
        assert_eq!(
            serde_json::from_str::<AccessRules>(&out).unwrap(),
            node.state.traffic_control_access_rules().unwrap()
        );
        let out = json(&["traffic-control", "blocklist"]).await;
        let blocklist = serde_json::from_str::<BlockedClients>(&out).unwrap();
        let [block] = blocklist.clients.try_into().unwrap();
        assert_eq!(block.client, "203.0.113.9");
        assert_eq!(blocklist.omitted, 0);
        let out = json(&["traffic-control", "simulation-gas-balances"]).await;
        assert_eq!(
            serde_json::from_str::<SimulationGasBalances>(&out).unwrap(),
            SimulationGasBalances::default()
        );
    }

    /// The answer of `value` with the field `newer-field`, as a later node
    /// answers it.
    fn with_newer_field(value: &impl Serialize) -> serde_json::Value {
        let mut answer = serde_json::to_value(value).unwrap();
        answer["newer-field"] = serde_json::json!({ "count": 7 });
        answer
    }

    #[tokio::test]
    async fn json_prints_the_answer_of_a_later_node_with_its_new_fields() {
        let node = start_admin_server(policy()).await;
        let status = with_newer_field(&node.status());
        let rules = with_newer_field(&node.state.traffic_control_access_rules().unwrap());
        let blocklist = with_newer_field(&BlockedClients::default());
        let balances = with_newer_field(&SimulationGasBalances::default());
        let answered = |answer: &serde_json::Value| {
            let answer = answer.clone();
            get(move || async move { axum::Json(answer) })
        };
        let url = serve_on_a_free_port(
            Router::new()
                .route(
                    TRAFFIC_CONTROL_ROUTE,
                    answered(&status).post(|| async { "Traffic control configured.\n" }),
                )
                .route(TRAFFIC_CONTROL_ACCESS_RULES_ROUTE, answered(&rules))
                .route(TRAFFIC_CONTROL_BLOCKLIST_ROUTE, answered(&blocklist))
                .route(
                    TRAFFIC_CONTROL_SIMULATION_GAS_BALANCES_ROUTE,
                    answered(&balances),
                ),
        )
        .await;
        for (args, expected) in [
            (&["traffic-control", "status"][..], &status),
            (&["traffic-control", "access-rules", "list"], &rules),
            (&["traffic-control", "blocklist"], &blocklist),
            (&["traffic-control", "simulation-gas-balances"], &balances),
            (
                &["traffic-control", "set", "--spam-threshold", "5"],
                &status,
            ),
        ] {
            let mut with_json = vec!["--json"];
            with_json.extend_from_slice(args);
            let printed = run(&url, &with_json).await.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&printed.out).unwrap(),
                *expected,
                "{args:?}: {}",
                printed.out
            );
        }
    }

    #[tokio::test]
    async fn escape_or_interrupt_at_a_question_means_no() {
        use inquire::InquireError;
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
        let save_args = [
            "traffic-control",
            "save",
            "--config",
            path.to_str().unwrap(),
        ];
        let set_args = ["traffic-control", "set", "--default-action", "deny"];
        for key in [
            || InquireError::OperationCanceled,
            || InquireError::OperationInterrupted,
        ] {
            let ask = |_: &str| answer_of_operator(Err(key()));
            let printed = run_asking(&node.url, &save_args, &ask).await.unwrap();
            assert!(
                printed.out.ends_with("Nothing written.\n"),
                "{}",
                printed.out
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                FULLNODE_CONFIG_TEMPLATE
            );
            assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
            let printed = run_asking(&node.url, &set_args, &ask).await.unwrap();
            assert_eq!(printed.notes, "Nothing changed.\n");
            assert_eq!(printed.out, "");
            assert_eq!(node.status().default_action, DefaultAction::Limit);
        }
        let error = run_asking(&node.url, &save_args, &|_: &str| {
            answer_of_operator(Err(InquireError::NotTTY))
        })
        .await
        .err()
        .unwrap();
        assert!(
            format!("{error:#}").contains("pass --yes to go on without asking"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn save_diffs_against_the_default_policy_when_the_file_has_no_policy_config() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
        let out = run_declining(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
            ],
        )
        .await
        .unwrap()
        .out;
        let changed_lines = out
            .lines()
            .filter(|line| {
                (line.starts_with('+') || line.starts_with('-'))
                    && !line.starts_with("+++")
                    && !line.starts_with("---")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            changed_lines,
            [
                "-dry-run: true",
                "+dry-run: false",
                "+access-rules:",
                "+  rules:",
                "+    - action: allow",
                "+      network: 198.51.100.0/24",
                "+  default: limit",
            ],
            "{out}"
        );
    }

    /// The cells of the row of `table` whose first cell is `first`.
    fn row_cells(table: &str, first: &str) -> Vec<String> {
        table
            .lines()
            .find_map(|line| {
                let cells = line
                    .split(['|', '│'])
                    .map(str::trim)
                    .filter(|cell| !cell.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                (cells.first().map(String::as_str) == Some(first)).then_some(cells)
            })
            .unwrap_or_else(|| panic!("no row {first:?} in\n{table}"))
    }

    /// The value in the row of `setting` of the status table `table`.
    fn status_row(table: &str, setting: &str) -> String {
        row_cells(table, setting)[1].clone()
    }

    #[test]
    fn the_status_table_prints_each_setting_in_its_own_row() {
        let status = TrafficControlStatus {
            error_threshold: Some(50),
            spam_threshold: Some(1000),
            dry_run: true,
            connection_blocklist_ttl_sec: 60,
            proxy_blocklist_ttl_sec: 70,
            default_action: DefaultAction::Deny,
            allow_rules: 2,
            deny_rules: 3,
            blocked_clients: 4,
            simulation_gas_limit: Some(SimulationGasLimitStatus {
                gas_per_sec: 1_000_000,
                burst_gas: 20_000_000,
            }),
            response_items_threshold: Some(2000),
            response_items_enabled: Some(false),
            rendered_fields_threshold: Some(3000),
            rendered_fields_enabled: Some(true),
        };
        let without_limits = TrafficControlStatus {
            error_threshold: None,
            spam_threshold: None,
            simulation_gas_limit: None,
            response_items_threshold: None,
            response_items_enabled: None,
            rendered_fields_threshold: None,
            rendered_fields_enabled: None,
            ..status
        };
        for (status, rows) in [
            (
                status,
                [
                    ("spam threshold", "1000"),
                    ("response items threshold", "2000"),
                    ("response items enabled", "false"),
                    ("rendered fields threshold", "3000"),
                    ("rendered fields enabled", "true"),
                    ("error threshold", "50"),
                    ("simulation gas per sec", "1000000"),
                    ("simulation burst gas", "20000000"),
                ],
            ),
            (
                without_limits,
                [
                    ("spam threshold", "off"),
                    ("response items threshold", "-"),
                    ("response items enabled", "-"),
                    ("rendered fields threshold", "-"),
                    ("rendered fields enabled", "-"),
                    ("error threshold", "off"),
                    ("simulation gas per sec", "-"),
                    ("simulation burst gas", "-"),
                ],
            ),
        ] {
            let (mut out, mut notes) = (Vec::new(), Vec::new());
            print_status(
                &status,
                &mut Output {
                    out: &mut out,
                    notes: &mut notes,
                    json: false,
                },
            )
            .unwrap();
            let table = String::from_utf8(out).unwrap();
            for (setting, value) in rows.into_iter().chain([
                ("dry run", "true"),
                ("connection blocklist TTL (s)", "60"),
                ("proxy blocklist TTL (s)", "70"),
                ("default action", "deny"),
                ("allow rules", "2"),
                ("deny rules", "3"),
                ("blocked clients", "4"),
            ]) {
                assert_eq!(status_row(&table, setting), value, "{table}");
            }
        }
    }

    /// The status shows `off` for the threshold of a spam or error policy that
    /// is off, as the node reports it, and the threshold of a policy that is
    /// on.
    #[tokio::test]
    async fn the_status_shows_off_for_the_threshold_of_a_policy_that_is_off() {
        for (spam_policy_type, error_policy_type, spam_threshold, error_threshold) in [
            (PolicyType::NoOp, PolicyType::NoOp, "off", "off"),
            (
                policy().spam_policy_type,
                policy().error_policy_type,
                "1000",
                "50",
            ),
        ] {
            let node = start_admin_server(PolicyConfig {
                spam_policy_type,
                error_policy_type,
                ..policy()
            })
            .await;
            let out = run(&node.url, &["traffic-control", "status"])
                .await
                .unwrap()
                .out;
            assert_eq!(status_row(&out, "spam threshold"), spam_threshold, "{out}");
            assert_eq!(
                status_row(&out, "error threshold"),
                error_threshold,
                "{out}"
            );
        }
    }

    /// Under dry run, the blocklist table starts with a line that says that
    /// the node serves the listed clients. The tool reads the dry run from
    /// the status of the node. With `--json` it prints what the node answers
    /// to the blocklist request, and asks for nothing else.
    #[tokio::test]
    async fn the_blocklist_says_when_dry_run_serves_the_listed_clients() {
        for dry_run in [true, false] {
            let node = start_admin_server(PolicyConfig {
                dry_run,
                ..blocking_policy()
            })
            .await;
            node.block_by_breach("203.0.113.9");
            let out = run(&node.url, &["traffic-control", "blocklist"])
                .await
                .unwrap()
                .out;
            assert_eq!(
                out.starts_with("Dry run is on: the node serves these clients\n"),
                dry_run,
                "{out}"
            );
            let cells = row_cells(&out, "203.0.113.9");
            assert_eq!(cells[..3], ["203.0.113.9", "false", "spam"], "{out}");
            let out = run(&node.url, &["--json", "traffic-control", "blocklist"])
                .await
                .unwrap()
                .out;
            let blocklist = serde_json::from_str::<BlockedClients>(&out).unwrap();
            assert_eq!(blocklist.clients.len(), 1, "{out}");
            assert_eq!(
                node.requests(),
                [
                    "GET /traffic-control?",
                    "GET /traffic-control/blocklist?",
                    "GET /traffic-control/blocklist?",
                ],
                "dry run {dry_run}"
            );
        }
    }

    /// The blocklist table has one row for each block, with its reason and
    /// seconds left.
    #[test]
    fn the_blocklist_table_shows_the_reason_and_the_seconds_left_of_each_block() {
        use iota_types::traffic_control::{BlockReason, BlockedClient};

        let blocklist = BlockedClients {
            clients: vec![
                BlockedClient {
                    client: "203.0.113.9".to_string(),
                    proxied: false,
                    reason: BlockReason::Error,
                    seconds_left: 3000,
                },
                BlockedClient {
                    client: "203.0.113.10".to_string(),
                    proxied: true,
                    reason: BlockReason::Spam,
                    seconds_left: 50,
                },
            ],
            omitted: 0,
        };
        let (mut out, mut notes) = (Vec::new(), Vec::new());
        print_blocklist(
            &blocklist,
            false,
            &mut Output {
                out: &mut out,
                notes: &mut notes,
                json: false,
            },
        )
        .unwrap();
        let table = String::from_utf8(out).unwrap();
        assert_eq!(
            row_cells(&table, "Client"),
            ["Client", "Through a fullnode", "Reason", "Seconds left"],
            "{table}"
        );
        assert_eq!(
            row_cells(&table, "203.0.113.9"),
            ["203.0.113.9", "false", "error", "3000"],
            "{table}"
        );
        assert_eq!(
            row_cells(&table, "203.0.113.10"),
            ["203.0.113.10", "true", "spam", "50"],
            "{table}"
        );
    }

    #[test]
    fn a_blocklist_with_a_reason_of_a_later_node_shows_it_as_unknown() {
        let blocklist: BlockedClients = serde_json::from_str(
            r#"{"clients": [{"client": "203.0.113.10", "proxied": false,
                "reason": "a-later-reason", "seconds_left": 30}], "omitted": 0}"#,
        )
        .expect("the tool reads a reason that it does not know");
        let (mut out, mut notes) = (Vec::new(), Vec::new());
        print_blocklist(
            &blocklist,
            false,
            &mut Output {
                out: &mut out,
                notes: &mut notes,
                json: false,
            },
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let row = out
            .lines()
            .find(|line| line.contains("203.0.113.10"))
            .unwrap_or_else(|| panic!("no row of the client: {out}"));
        assert!(row.contains(" unknown "), "{row}");
    }

    #[test]
    fn the_gas_balances_name_the_client_and_count_the_entries_left_out() {
        let balances = SimulationGasBalances {
            balances: vec![ClientGasBalance {
                client: "198.51.100.2".to_string(),
                gas: 42,
            }],
            omitted: 1,
        };
        let (mut out, mut notes) = (Vec::new(), Vec::new());
        print_gas_balances(
            &balances,
            &mut Output {
                out: &mut out,
                notes: &mut notes,
                json: false,
            },
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("198.51.100.2"), "{out}");
        assert!(out.ends_with("1 more gas balances not shown.\n"), "{out}");
        assert!(notes.is_empty());
    }

    /// The `yes` of `save`: it writes without asking, as with `--yes`.
    const SKIP_THE_QUESTION: bool = true;
    /// The `yes` of `save`: it asks before it writes.
    const ASK_THE_QUESTION: bool = false;

    fn find_backups(dir: &Path) -> Vec<PathBuf> {
        let mut backups = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                entry
                    .extension()
                    .is_some_and(|extension| extension == "bak")
            })
            .collect::<Vec<_>>();
        backups.sort();
        backups
    }

    /// Loads and checks `path` as the node does at its start.
    fn load(path: &Path) -> NodeConfig {
        let config = NodeConfig::load(path).unwrap();
        config.validate().unwrap();
        config
    }

    #[tokio::test]
    async fn save_shows_the_change_keeps_a_backup_and_writes_a_config_that_loads() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Not the mode a backup is created with, to show that it is copied.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let path_arg = path.to_str().unwrap();

        // Not confirmed: the file stays as it was.
        let out = run_declining(
            &node.url,
            &["traffic-control", "save", "--config", path_arg],
        )
        .await
        .unwrap()
        .out;
        assert!(out.starts_with("The policy-config changes:\n"), "{out}");
        assert!(out.contains("\n+dry-run: false\n"), "{out}");
        assert!(out.ends_with("Nothing written.\n"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            FULLNODE_CONFIG_TEMPLATE
        );

        let out = run(
            &node.url,
            &["traffic-control", "save", "--config", path_arg, "--yes"],
        )
        .await
        .unwrap()
        .out;
        assert!(out.contains("kept the old file"), "{out}");
        let [backup] = find_backups(dir.path()).try_into().unwrap();
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            FULLNODE_CONFIG_TEMPLATE
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&path, &backup] {
                let mode = std::fs::metadata(file).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o640, "{}", file.display());
            }
        }
        let saved = load(&path)
            .policy_config
            .expect("the policy config is saved");
        assert_eq!(saved.access_rules, policy().access_rules);
        assert!(!saved.dry_run);

        // A second save finds nothing to change.
        let out = run(
            &node.url,
            &["traffic-control", "save", "--config", path_arg],
        )
        .await
        .unwrap()
        .out;
        assert_eq!(
            out,
            "The node config already holds the settings in force.\n"
        );
    }

    #[tokio::test]
    async fn save_replaces_the_policy_config_the_file_holds() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let old_policy = PolicyConfig {
            dry_run: true,
            ..policy()
        };
        let mut old: serde_yaml::Mapping = serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
        old.insert(
            "policy-config".into(),
            serde_yaml::to_value(&old_policy).unwrap(),
        );
        std::fs::write(&path, serde_yaml::to_string(&old).unwrap()).unwrap();

        let out = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .unwrap()
        .out;
        assert!(
            out.contains("--- policy-config\n+++ policy-config\n"),
            "{out}"
        );
        assert!(out.contains("\n-dry-run: true\n"), "{out}");
        assert!(out.contains("\n+dry-run: false\n"), "{out}");
        let mut new: serde_yaml::Mapping =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let saved = new.remove(&"policy-config".into()).unwrap();
        old.remove(&"policy-config".into());
        assert_eq!(new, old);
        assert!(
            !serde_yaml::from_value::<PolicyConfig>(saved)
                .unwrap()
                .dry_run
        );
        load(&path);
    }

    /// `save` writes the response-item and the rendered-field limits in
    /// force. A limit that is off has no key, also one that the node started
    /// with, so the node starts with it off and its threshold is lost.
    #[tokio::test]
    async fn save_writes_the_limits_on_response_items_and_rendered_fields_that_are_on() {
        let mut started_with = policy();
        let PolicyType::FreqThreshold(spam) = &mut started_with.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        spam.rendered_fields_threshold = Some(3000);
        let node = start_fullnode_admin_server(started_with).await;
        run(
            &node.url,
            &[
                "traffic-control",
                "set",
                "--response-items-threshold",
                "2000",
                "--rendered-fields-enabled",
                "false",
            ],
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();

        let out = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .unwrap()
        .out;
        assert!(out.contains("response-items-threshold: 2000\n"), "{out}");
        assert!(!out.contains("rendered-fields-threshold"), "{out}");
        let saved = load(&path)
            .policy_config
            .expect("the policy config is saved");
        let PolicyType::FreqThreshold(spam) = &saved.spam_policy_type else {
            panic!("the spam policy rate limits");
        };
        assert_eq!(
            (
                spam.response_items_threshold,
                spam.rendered_fields_threshold
            ),
            (Some(2000), None)
        );
    }

    #[tokio::test]
    async fn save_writes_the_rules_in_the_order_that_the_node_holds_them() {
        let start = PolicyConfig {
            access_rules: AccessRules {
                rules: vec![
                    rule(AccessRuleAction::Deny, "198.51.100.7/32"),
                    rule(AccessRuleAction::Allow, "198.51.100.0/24"),
                ],
                ..Default::default()
            },
            ..policy()
        };
        let node = start_admin_server(start.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let mut config: serde_yaml::Mapping =
            serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
        config.insert(
            "policy-config".into(),
            serde_yaml::to_value(&start).unwrap(),
        );
        std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();

        let printed = run(
            &node.url,
            &[
                "traffic-control",
                "access-rules",
                "add",
                "deny",
                "198.51.100.0/25",
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            printed.out,
            format!(
                "Added deny 198.51.100.0/25 before allow 198.51.100.0/24, which holds it.\n\
                 {UNTIL_RESTART}"
            )
        );
        let held = vec![
            rule(AccessRuleAction::Deny, "198.51.100.7/32"),
            rule(AccessRuleAction::Deny, "198.51.100.0/25"),
            rule(AccessRuleAction::Allow, "198.51.100.0/24"),
        ];
        assert_eq!(
            node.state.traffic_control_access_rules().unwrap().rules,
            held
        );

        run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        let positions = [
            "198.51.100.7/32",
            "198.51.100.0/25",
            "network: 198.51.100.0/24",
        ]
        .map(|network| {
            saved
                .find(network)
                .unwrap_or_else(|| panic!("{network}: {saved}"))
        });
        assert!(positions.is_sorted(), "{saved}");
        let loaded = load(&path).policy_config.unwrap();
        assert_eq!(loaded.access_rules.rules, held);
    }

    #[tokio::test]
    async fn save_sees_the_same_rules_in_another_order_as_a_change() {
        let rules = |networks: [&str; 2]| PolicyConfig {
            access_rules: AccessRules {
                rules: networks
                    .map(|network| rule(AccessRuleAction::Deny, network))
                    .to_vec(),
                ..Default::default()
            },
            ..policy()
        };
        let node = start_admin_server(rules(["192.0.2.0/24", "198.51.100.0/24"])).await;
        for (file_order, changed) in [
            (["192.0.2.0/24", "198.51.100.0/24"], false),
            (["198.51.100.0/24", "192.0.2.0/24"], true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fullnode.yaml");
            let mut config: serde_yaml::Mapping =
                serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
            config.insert(
                "policy-config".into(),
                serde_yaml::to_value(rules(file_order)).unwrap(),
            );
            std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
            let out = run(
                &node.url,
                &[
                    "traffic-control",
                    "save",
                    "--config",
                    path.to_str().unwrap(),
                    "--yes",
                ],
            )
            .await
            .unwrap()
            .out;
            assert_eq!(
                out.contains("--- policy-config\n+++ policy-config\n"),
                changed,
                "{file_order:?}: {out}"
            );
            assert_eq!(
                out.contains("The node config already holds the settings in force."),
                !changed,
                "{file_order:?}: {out}"
            );
            assert_eq!(
                load(&path).policy_config.unwrap().access_rules.rules,
                node.state.traffic_control_access_rules().unwrap().rules
            );
        }
    }

    #[tokio::test]
    async fn save_finds_no_change_in_rules_that_the_node_holds_in_canonical_form() {
        let plain_rules = PolicyConfig {
            access_rules: AccessRules {
                rules: vec![
                    rule(AccessRuleAction::Allow, "203.0.113.7"),
                    rule(AccessRuleAction::Allow, "::ffff:198.51.100.0/120"),
                    rule(AccessRuleAction::Deny, "2001:db8::1"),
                ],
                // The node reports them as 10.0.0.5/32 with no header, and
                // 10.0.1.0/24 with the name in lower case.
                forwarders: vec![
                    Forwarder {
                        network: "10.0.0.5".to_string(),
                        header: Some(ForwarderHeader::default()),
                    },
                    Forwarder {
                        network: "10.0.1.0/24".to_string(),
                        header: Some(ForwarderHeader {
                            name: "X-Real-IP".to_string(),
                        }),
                    },
                ],
                ..Default::default()
            },
            ..policy()
        };
        let node = start_admin_server(plain_rules.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let mut config: serde_yaml::Mapping =
            serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
        config.insert(
            "policy-config".into(),
            serde_yaml::to_value(&plain_rules).unwrap(),
        );
        let config_text = serde_yaml::to_string(&config).unwrap();
        std::fs::write(&path, &config_text).unwrap();

        let out = run_declining(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
            ],
        )
        .await
        .unwrap()
        .out;
        assert_eq!(
            out,
            "The node config already holds the settings in force.\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);
    }

    /// The node clamps a `client-threshold` and a `proxied-client-threshold`
    /// above 10^9 at start, and the config that it saves holds the clamped
    /// `client-threshold`. A file with a higher value holds the settings in
    /// force.
    #[tokio::test]
    async fn save_finds_no_change_in_thresholds_that_the_node_clamps() {
        let mut high_thresholds = policy();
        for policy_type in [
            &mut high_thresholds.spam_policy_type,
            &mut high_thresholds.error_policy_type,
        ] {
            let PolicyType::FreqThreshold(config) = policy_type else {
                panic!("the policies of the test are freq-threshold");
            };
            config.client_threshold = 5_000_000_000;
            config.proxied_client_threshold = 5_000_000_000;
        }
        // Only the spam policy takes the response limits.
        let PolicyType::FreqThreshold(spam) = &mut high_thresholds.spam_policy_type else {
            panic!("the spam policy of the test is freq-threshold");
        };
        spam.response_items_threshold = Some(5_000_000_000);
        spam.rendered_fields_threshold = Some(5_000_000_000);
        let node = start_admin_server(high_thresholds.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let mut config: serde_yaml::Mapping =
            serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
        config.insert(
            "policy-config".into(),
            serde_yaml::to_value(&high_thresholds).unwrap(),
        );
        let config_text = serde_yaml::to_string(&config).unwrap();
        std::fs::write(&path, &config_text).unwrap();

        let out = run_declining(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
            ],
        )
        .await
        .unwrap()
        .out;
        assert_eq!(
            out,
            "The node config already holds the settings in force.\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);
    }

    #[tokio::test]
    async fn save_with_an_output_leaves_the_config_as_it_is() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let output_path = dir.path().join("new.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();

        let out = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--output",
                output_path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .unwrap()
        .out;
        assert!(
            out.ends_with(&format!(
                "Wrote {}. Move it over {} for the node to read it at its next start.\n",
                output_path.display(),
                std::fs::canonicalize(&path).unwrap().display()
            )),
            "{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            FULLNODE_CONFIG_TEMPLATE
        );
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
        assert_eq!(
            load(&output_path).policy_config.unwrap().access_rules,
            policy().access_rules
        );

        let error = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--output",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .err()
        .unwrap();
        assert!(
            error.to_string().contains("names the node config"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            FULLNODE_CONFIG_TEMPLATE
        );
    }

    #[tokio::test]
    async fn save_without_an_admin_url_reads_the_node_at_the_admin_address_of_its_config() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let address = node.url.trim_start_matches("http://");
        std::fs::write(
            &path,
            format!("{FULLNODE_CONFIG_TEMPLATE}\nadmin-interface-address: \"{address}\"\n"),
        )
        .unwrap();

        run_admin_command(
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
            &|question: &str| panic!("the command asked {question:?}"),
        )
        .await
        .unwrap();
        assert_eq!(node.requests(), ["GET /traffic-control/config?"]);
        assert_eq!(
            load(&path).policy_config.unwrap().access_rules,
            policy().access_rules
        );
    }

    #[tokio::test]
    async fn save_refuses_a_config_with_which_the_node_would_not_start() {
        let node = start_admin_server(PolicyConfig {
            simulation_gas_limit: Some(SimulationGasLimitConfig {
                gas_per_sec: 1_000_000,
                burst_gas: 20_000_000,
            }),
            ..policy()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("validator.yaml");
        let validator_config = format!(
            "{FULLNODE_CONFIG_TEMPLATE}\nconsensus-config:\n  db-path: /opt/iota/db/consensus_db\n"
        );
        std::fs::write(&path, &validator_config).unwrap();
        assert!(load(&path).is_validator());

        let error = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .err()
        .unwrap();
        let error = format!("{error:#}");
        assert!(error.contains("the node would not start"), "{error}");
        assert!(error.contains("validators serve no simulations"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), validator_config);
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
    }

    #[tokio::test]
    async fn save_refuses_a_config_in_which_another_setting_would_change() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        // The plain scalar `1.10` reads as the path `1.10`, and is written
        // again as the number `1.1`.
        let config = FULLNODE_CONFIG_TEMPLATE
            .replace("db-path: \"/opt/iota/db/authorities_db\"", "db-path: 1.10");
        assert_ne!(config, FULLNODE_CONFIG_TEMPLATE);
        std::fs::write(&path, &config).unwrap();
        assert_eq!(load(&path).db_path, PathBuf::from("1.10"));

        let error = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .err()
        .unwrap();
        assert!(error.to_string().contains("db-path"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
    }

    #[tokio::test]
    async fn save_with_an_output_writes_it_also_when_the_config_holds_the_settings() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let output_path = dir.path().join("new.yaml");
        let mut config: serde_yaml::Mapping =
            serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
        config.insert(
            "policy-config".into(),
            serde_yaml::to_value(policy()).unwrap(),
        );
        let config_text = serde_yaml::to_string(&config).unwrap();
        std::fs::write(&path, &config_text).unwrap();

        let out = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--output",
                output_path.to_str().unwrap(),
            ],
        )
        .await
        .unwrap()
        .out;
        assert!(
            out.starts_with("The node config already holds the settings in force.\n"),
            "{out}"
        );
        assert!(
            out.contains(&format!("Wrote {}.", output_path.display())),
            "{out}"
        );
        assert_eq!(std::fs::read_to_string(&output_path).unwrap(), config_text);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_write_that_fails_leaves_the_directory_as_it_was_in_each_mode() {
        // A file cannot replace a directory that holds a file. The move to
        // `target` fails after the new config is written to a temporary file,
        // and, in place, after the old config is kept as a backup.
        for in_place in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fullnode.yaml");
            let target = if in_place {
                path.clone()
            } else {
                dir.path().join("new.yaml")
            };
            if !in_place {
                std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
            }
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join("kept"), "kept").unwrap();
            let before = list_files_with_contents(dir.path());
            let change = PolicyConfigChange {
                old_config: "old".to_string(),
                new_config: "new".to_string(),
                old_policy_config: String::new(),
                new_policy_config: String::new(),
            };
            let mut out = Vec::new();

            let error = write_saved_config(
                &path,
                (!in_place).then_some(target.as_path()),
                &change,
                &mut out,
            )
            .unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains(&format!("cannot write {}", target.display())),
                "in place {in_place}: {error:#}"
            );
            assert!(out.is_empty(), "in place {in_place}");
            assert_eq!(
                list_files_with_contents(dir.path()),
                before,
                "in place {in_place}"
            );
        }
    }

    /// Every file under `dir`, with its path relative to `dir` and its
    /// contents, in path order.
    fn list_files_with_contents(dir: &Path) -> Vec<(PathBuf, String)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    out.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read_to_string(&path).unwrap(),
                    ));
                }
            }
        }
        let mut files = Vec::new();
        walk(dir, dir, &mut files);
        files.sort();
        files
    }

    /// A config that sets only some keys of `policy-config` holds the
    /// settings in force of a node that runs the default policy with these
    /// keys, so `save` finds no change, and the file stays as it is.
    #[tokio::test]
    async fn save_finds_no_change_for_a_policy_config_that_sets_only_some_keys() {
        let node = start_fullnode_admin_server(PolicyConfig {
            dry_run: false,
            ..PolicyConfig::default_dos_protection_policy()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let config_text = format!("{FULLNODE_CONFIG_TEMPLATE}\npolicy-config:\n  dry-run: false\n");
        std::fs::write(&path, &config_text).unwrap();

        let out = run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
            ],
        )
        .await
        .unwrap()
        .out;
        assert_eq!(
            out,
            "The node config already holds the settings in force.\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config_text);
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn save_leaves_a_config_that_takes_the_settings_in_force_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
        // The config holds no policy-config, so the node runs the default.
        let in_force = load(&path).policy_config.unwrap();
        let mut out = Vec::new();
        save(
            &path,
            None,
            &in_force,
            SKIP_THE_QUESTION,
            &mut out,
            &|_: &str| Ok(true),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "The node config already holds the settings in force.\n"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            FULLNODE_CONFIG_TEMPLATE
        );
    }

    /// Output that a test can read while the code under test still holds it.
    #[derive(Clone, Default)]
    struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl SharedOutput {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn save_shows_only_the_policy_config_change_and_asks() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        // The template holds no key, so the node config takes a random one.
        let template: NodeConfig = serde_yaml::from_str(FULLNODE_CONFIG_TEMPLATE).unwrap();
        let key = serde_yaml::to_value(&template.network_key_pair).unwrap()["value"]
            .as_str()
            .unwrap()
            .to_string();
        std::fs::write(
            &path,
            format!(
                "{FULLNODE_CONFIG_TEMPLATE}\n# The network key of this node.\nnetwork-key-pair:\n  \
                 value: {key}\n"
            ),
        )
        .unwrap();
        let shown = SharedOutput::default();
        let shown_when_asked = Mutex::new(None);
        let mut output = Output {
            out: &mut shown.clone(),
            notes: &mut Vec::new(),
            json: false,
        };
        let command = AdminCommand::try_parse_from([
            "admin",
            "--admin-url",
            &node.url,
            "traffic-control",
            "save",
            "--config",
            path.to_str().unwrap(),
        ])
        .unwrap();
        command
            .run(&mut output, &|_: &str| {
                *shown_when_asked.lock().unwrap() = Some(shown.text());
                Ok(false)
            })
            .await
            .unwrap();
        let shown_when_asked = shown_when_asked.into_inner().unwrap().expect("save asks");
        assert!(
            shown_when_asked.starts_with("The policy-config changes:\n--- policy-config\n"),
            "{shown_when_asked}"
        );
        assert!(
            shown_when_asked.contains("\n+dry-run: false\n"),
            "{shown_when_asked}"
        );
        for other in [
            &key,
            "db-path",
            "comment",
            "# ",
            "loses",
            "keeps its settings",
        ] {
            assert!(
                !shown_when_asked.contains(other),
                "{other:?} in {shown_when_asked}"
            );
        }
        assert_eq!(
            shown.text(),
            format!("{shown_when_asked}Nothing written.\n")
        );
    }

    #[test]
    fn save_refuses_a_config_that_changed_while_it_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
        let edited = format!("{FULLNODE_CONFIG_TEMPLATE}\n# edited\n");
        let error = save(
            &path,
            None,
            &policy(),
            ASK_THE_QUESTION,
            &mut Vec::new(),
            &|_: &str| {
                std::fs::write(&path, &edited).unwrap();
                Ok(true)
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("changed since it was read"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn save_refuses_settings_this_tool_does_not_know() {
        // The node answers JSON text; 0.2 is not exact as an `f32`.
        let held = PolicyConfig {
            spam_sample_rate: Weight::new(0.2).unwrap(),
            ..policy()
        };
        let text = serde_json::to_string(&held).unwrap();
        assert!(text.contains("\"spam-sample-rate\":0.2"), "{text}");
        let mut answered: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parse_policy_config_without_loss(answered.clone())
                .unwrap()
                .access_rules,
            policy().access_rules
        );
        answered["new-setting"] = serde_json::json!(true);
        let error = parse_policy_config_without_loss(answered).unwrap_err();
        assert!(
            error.to_string().contains("read the policy-config"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn save_against_a_node_with_a_setting_this_tool_does_not_know_changes_no_file() {
        let mut answered = serde_json::to_value(policy()).unwrap();
        answered["new-setting"] = serde_json::json!(true);
        let url = serve_on_a_free_port(Router::new().route(
            TRAFFIC_CONTROL_CONFIG_ROUTE,
            get(move || async move { axum::Json(answered) }),
        ))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();

        let error = run(
            &url,
            &[
                "traffic-control",
                "save",
                "--config",
                path.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .contains("read the policy-config differently"),
            "{error:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            FULLNODE_CONFIG_TEMPLATE
        );
        assert_eq!(find_backups(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_config_that_disappears_before_its_mode_is_read_is_named_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("fullnode.yaml");
        let missing_name = missing.display().to_string();
        let error = backup(&missing, "old", 7).unwrap_err();
        assert!(error.to_string().contains(&missing_name), "{error:#}");
        let target = dir.path().join("new.yaml");
        let error = replace_file_atomically(&target, "new", &missing).unwrap_err();
        assert!(error.to_string().contains(&missing_name), "{error:#}");
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_group_is_set_alone_when_the_owner_cannot_be() {
        const OWN_USER: u32 = 1000;
        const OTHER_USER: u32 = 1001;
        const SHARED_GROUP: u32 = 2000;
        let owner_and_group = Mutex::new((OWN_USER, OWN_USER));
        // Refuses to give the file away, as for anyone but root.
        let chown = |uid: Option<u32>, gid: Option<u32>| {
            if uid.is_some_and(|uid| uid != OWN_USER) {
                return Err(std::io::Error::from(ErrorKind::PermissionDenied));
            }
            let mut owner_and_group = owner_and_group.lock().unwrap();
            *owner_and_group = (
                uid.unwrap_or(owner_and_group.0),
                gid.unwrap_or(owner_and_group.1),
            );
            Ok(())
        };
        set_owner_and_group_or_only_group(OTHER_USER, SHARED_GROUP, &chown);
        assert_eq!(*owner_and_group.lock().unwrap(), (OWN_USER, SHARED_GROUP));
    }

    #[cfg(unix)]
    #[test]
    fn a_written_config_with_another_owner_or_group_than_the_old_one_is_warned_about() {
        use std::os::unix::fs::MetadataExt;

        // Stands for a node config of root, which only root can give the
        // written file.
        let root_config = Path::new("/");
        let dir = tempfile::tempdir().unwrap();
        let output_path = dir.path().join("new.yaml");
        let mut out = Vec::new();
        write_output(root_config, &output_path, "config", &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let old = std::fs::metadata(root_config).unwrap();
        let new = std::fs::metadata(&output_path).unwrap();
        if (new.uid(), new.gid()) == (old.uid(), old.gid()) {
            // The test runs as root.
            assert!(!out.contains("Warning"), "{out}");
        } else {
            assert!(
                out.contains(&format!(
                    "Warning: {} has the owner and group {}:{}, but the old config had {}:{};",
                    output_path.display(),
                    new.uid(),
                    new.gid(),
                    old.uid(),
                    old.gid()
                )),
                "{out}"
            );
        }
    }

    #[test]
    fn a_backup_never_replaces_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        std::fs::write(&path, "config").unwrap();
        let first = backup(&path, "first", 7).unwrap();
        let second = backup(&path, "second", 7).unwrap();
        assert_eq!(first, dir.path().join("fullnode.yaml.7.bak"));
        assert_eq!(second, dir.path().join("fullnode.yaml.7.1.bak"));
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_through_a_symbolic_link_writes_the_file_it_names() {
        let node = start_admin_server(policy()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fullnode.yaml");
        let link = dir.path().join("config.yaml");
        std::fs::write(&path, FULLNODE_CONFIG_TEMPLATE).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();

        run(
            &node.url,
            &[
                "traffic-control",
                "save",
                "--config",
                link.to_str().unwrap(),
                "--yes",
            ],
        )
        .await
        .unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            load(&path).policy_config.unwrap().access_rules,
            policy().access_rules
        );
    }
}
