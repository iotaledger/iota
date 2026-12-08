// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    cmp::Eq,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::{Debug, Display, Formatter, Write},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

use anyhow::{Context, anyhow, bail, ensure};
use bip32::DerivationPath;
use clap::*;
use colored::Colorize;
use fastcrypto::encoding::{Base64, Encoding};
use futures::{StreamExt, TryStreamExt};
use iota_config::verifier_signing_config::VerifierSigningConfig;
use iota_grpc_client::{
    GrpcClient,
    read_mask_fields::{
        DynamicFieldField, EpochField, ObjectField, OwnedObjectField, ServiceInfoField,
        TransactionField,
    },
};
use iota_grpc_types::{
    read_mask_fields::SimulateField, v1::transaction_execution_service::SimulatedTransaction,
};
use iota_json::IotaJsonValue;
use iota_json_rpc_types::{IotaExecutionStatus, IotaTransactionBlockEffectsAPI};
use iota_keys::keystore::{AccountKeystore, StoredKey};
use iota_move::manage_package::resolve_lock_file_path;
use iota_move_build::{
    BuildConfig, CompiledPackage, ProtocolBuildConfig, build_from_resolution_graph,
    check_conflicting_addresses, check_invalid_dependencies, check_unpublished_dependencies,
    gather_published_ids, implicit_deps,
};
use iota_package_management::{
    LockCommand, PublishedAtError,
    system_package_versions::{latest_system_packages, system_packages_for_protocol},
};
use iota_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use iota_sdk::{
    IOTA_DEVNET_GAS_URL, IOTA_DEVNET_URL, IOTA_LOCAL_NETWORK_GAS_URL, IOTA_LOCAL_NETWORK_URL,
    IOTA_LOCAL_NETWORK_URL_0, IOTA_TESTNET_GAS_URL, IOTA_TESTNET_URL, IotaClient,
    iota_client_config::{IotaClientConfig, IotaEnv},
    wallet_context::WalletContext,
};
use iota_sdk_move_types::iota_framework::{
    account::AuthenticatorFunctionRefV1Key, dynamic_field::Field,
};
use iota_sdk_transaction_builder::{TransactionBuilderLedgerClient, unresolved};
use iota_sdk_types::{
    Address, Argument, Command, GasCostSummary, Identifier, MoveAuthenticatorV1, MovePackage,
    MovePackageData, ObjectData, ObjectId, ObjectReference, ObjectType, Owner,
    SenderSignedTransaction, SharedObjectReference, SignatureScheme, StructTag, Transaction,
    TransactionDigest, TransactionKind, TypeTag, UserSignature, Version,
    crypto::{Intent, IntentMessage},
};
use iota_source_validation::{BytecodeSourceVerifier, ValidationMode};
use iota_types::{
    account_abstraction::authenticator_function::{
        AuthenticatorFunctionRefV1, derive_authenticator_function_ref_v1_dynamic_field_id,
    },
    coin::{PAY_SPLIT_N_FUNC_NAME, PAY_SPLIT_VEC_FUNC_NAME},
    crypto::EmptySignInfo,
    digests::ChainIdentifier,
    dynamic_field::DynamicFieldType,
    effects::TransactionEffectsAPI,
    error::IotaError,
    gas_coin::GasCoin,
    message_envelope::Envelope,
    metrics::BytecodeVerifierMetrics,
    move_package::UpgradeCap,
    parse_iota_type_tag,
    transaction::{
        CallArg, InputObjectKind, TransactionAPI, TransactionEnvelope, TransactionKindExt,
    },
};
use json_to_table::json_to_table;
use move_binary_format::CompiledModule;
use move_bytecode_verifier_meter::Scope;
use move_package::{BuildConfig as MoveBuildConfig, source_package::parsed_manifest::Dependencies};
use move_symbol_pool::Symbol;
use prometheus_filtered::Registry;
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{Value, json};
use strum::{Display, EnumString};
use tabled::{
    builder::Builder as TableBuilder,
    settings::{
        Alignment as TableAlignment, Border as TableBorder, Modify as TableModify,
        Panel as TablePanel, Style as TableStyle,
        object::{Cell as TableCell, Columns as TableCols, Rows as TableRows},
        span::Span as TableSpan,
        style::HorizontalLine,
    },
};
use tracing::{debug, warn};

use crate::{
    PrintableResult,
    client_ptb::ptb::{PTB, PTBCommandResult},
    displays::{DevInspectOutput, DryRunOutput, Pretty},
    key_identity::{KeyIdentity, get_identity_address, get_identity_address_from_keystore},
    keytool::{Key, lowercase_key_scheme},
    local_simulation::{
        estimate_local_gas_budget, execute_local_dev_inspect, execute_local_dry_run,
    },
    signing::{SignData, get_shared_object_version, sign_secure, sign_transaction},
    upgrade_compatibility::check_compatibility,
    verifier_meter::{AccumulatingMeter, Accumulator},
};

static USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);

/// Only to be used within CLI
pub const GAS_SAFE_OVERHEAD: u64 = 1000;

#[derive(Parser)]
pub enum IotaClientCommands {
    /// Default address used for commands when none specified
    ActiveAddress,
    /// Default environment used for commands when none specified
    ActiveEnv,
    /// Add an existing account address to the keystore
    AddAccount {
        /// The object ID of the account
        address: Address,
        /// The alias must start with a letter and can contain only letters,
        /// digits, hyphens (-), or underscores (_)
        #[arg(long)]
        alias: Option<String>,
    },
    /// Obtain the Addresses managed by the client.
    Addresses {
        /// Sort by alias instead of address
        #[arg(long, short = 's')]
        sort_by_alias: bool,
    },
    /// List the coin balance of an address
    Balance {
        /// Address (or its alias)
        #[arg(value_parser)]
        address: Option<KeyIdentity>,
        /// Show balance for the specified coin (e.g., 0x2::iota::IOTA).
        /// All coins will be shown if none is passed.
        #[arg(long, required = false)]
        coin_type: Option<String>,
        /// Show a list with each coin's object ID and balance
        #[arg(long, required = false)]
        with_coins: bool,
    },
    /// Call Move function
    Call {
        /// Object ID of the package, which contains the module
        #[arg(long)]
        package: ObjectId,
        /// The name of the module in the package
        #[arg(long)]
        module: String,
        /// Function name in module
        #[arg(long)]
        function: String,
        /// Type arguments to the generic function being called.
        /// All must be specified, or the call will fail.
        #[arg(
            long,
            value_parser = parse_iota_type_tag,
            num_args(1..),
        )]
        type_args: Vec<TypeTag>,
        /// Simplified ordered args like in the function syntax
        /// ObjectIDs, Addresses must be hex strings
        #[arg(long, num_args(1..))]
        args: Vec<IotaJsonValue>,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Query the chain identifier from the rpc endpoint.
    ChainIdentifier,
    /// Query a dynamic field by its address.
    #[command(name = "dynamic-field")]
    DynamicFieldQuery {
        /// The ID of the parent object
        #[arg(name = "object_id")]
        id: ObjectId,
        /// Optional paging cursor
        #[arg(long)]
        cursor: Option<ObjectId>,
        /// Maximum item returned per page
        #[arg(long, default_value = "50")]
        limit: usize,
    },
    /// List all IOTA environments
    Envs,
    /// Execute a Signed Transaction. This is useful when the user prefers to
    /// sign elsewhere and use this command to execute.
    ExecuteSignedTx {
        /// BCS serialized transaction data bytes without its type tag, as
        /// base64 encoded string. This is the output of iota client command
        /// using --serialize-unsigned-transaction.
        #[arg(long)]
        tx_bytes: String,
        /// A list of Base64 encoded signatures `flag || signature || pubkey`,
        /// separated by space.
        #[arg(long, num_args(1..), required = true)]
        signatures: Vec<String>,
    },
    /// Execute a combined serialized SenderSignedTransaction string.
    ExecuteCombinedSignedTx {
        /// BCS serialized sender signed data, as base64 encoded string. This is
        /// the output of iota client command using
        /// --serialize-signed-transaction.
        #[arg(long)]
        signed_tx_bytes: String,
    },
    /// Create signature using the private key for the given address (or its
    /// alias) in iota keystore or the auth args for a MoveAuthenticator. Any
    /// signature commits to a [struct IntentMessage] consisting of the
    /// Base64 encoded of the BCS serialized transaction bytes itself and
    /// its intent. If intent is absent, default will be used.
    Sign {
        #[arg(long)]
        address: KeyIdentity,
        #[arg(long)]
        data: String,
        #[arg(long)]
        intent: Option<Intent>,
        /// Auth input objects or primitive values for the Move authenticate
        /// function
        #[arg(long, num_args = 1..)]
        auth_call_args: Option<Vec<String>>,
        /// Auth type arguments for the Move authenticate function
        #[arg(long, num_args = 1..)]
        auth_type_args: Option<Vec<String>>,
    },
    /// Request gas coin from faucet. By default, it will use the active address
    /// and the active network.
    Faucet {
        /// Address (or its alias)
        #[arg(long, value_parser)]
        address: Option<KeyIdentity>,
        /// The url to the faucet
        #[arg(long)]
        url: Option<String>,
    },
    /// Obtain all gas objects owned by the address.
    /// An address' alias can be used instead of the address.
    Gas {
        /// Address (or its alias) owning the objects
        #[arg(name = "owner_address", value_parser)]
        address: Option<KeyIdentity>,
    },
    /// Merge two coin objects into one coin
    MergeCoin {
        /// The address of the coin to merge into.
        #[arg(long)]
        primary_coin: ObjectId,
        /// The address of the coin to be merged.
        #[arg(long)]
        coin_to_merge: ObjectId,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Generate new address and keypair with optional key scheme {ed25519 |
    /// secp256k1 | secp256r1} which defaults to ed25519, optional alias which
    /// defaults to a random one, optional word length { word12 | word15 |
    /// word18 | word21 | word24} which defaults to word12, and optional
    /// derivation path which defaults to m/44'/4218'/0'/0'/0' for ed25519,
    /// m/54'/4218'/0'/0/0 for secp256k1 or m/74'/4218'/0'/0/0 for secp256r1.
    NewAddress {
        #[arg(long, default_value = "ed25519")]
        key_scheme: SignatureScheme,
        /// The alias must start with a letter and can contain only letters,
        /// digits, hyphens (-), or underscores (_).
        #[arg(long)]
        alias: Option<String>,
        #[arg(long)]
        word_length: Option<String>,
        #[arg(long)]
        derivation_path: Option<DerivationPath>,
    },
    /// Add new IOTA environment.
    NewEnv {
        /// The alias for the environment.
        #[arg(long)]
        alias: String,
        /// The RPC Url, for example http://127.0.0.1:9000.
        #[arg(long, value_hint = ValueHint::Url)]
        rpc: String,
        /// Optional GraphQL Url, for example http://127.0.0.1:8000.
        #[arg(long, value_hint = ValueHint::Url)]
        graphql: Option<String>,
        /// Optional gRPC Url, for example http://127.0.0.1:9000.
        #[arg(long, value_hint = ValueHint::Url)]
        grpc: Option<String>,
        #[arg(long, help = "Basic auth in the format of username:password")]
        basic_auth: Option<String>,
        /// Optional faucet Url, for example http://127.0.0.1:9123/v1/gas.
        #[arg(long, value_hint = ValueHint::Url)]
        faucet: Option<String>,
    },
    /// Get object info
    Object {
        /// Object ID of the object to fetch
        #[arg(name = "object_id")]
        id: ObjectId,
        /// Return the bcs serialized version of the object
        #[arg(long)]
        bcs: bool,
    },
    /// Obtain all objects owned by the address. It also accepts an address by
    /// its alias.
    Objects {
        /// Address owning the object. If no address is provided, it will show
        /// all objects owned by `iota client active-address`.
        #[arg(name = "owner_address")]
        address: Option<KeyIdentity>,
    },
    /// Pay coins to recipients following specified amounts, with input coins.
    /// Length of recipients must be the same as that of amounts.
    Pay {
        /// The input coins to be used for pay recipients, following the
        /// specified amounts.
        #[arg(long, num_args(1..))]
        input_coins: Vec<ObjectId>,
        /// The recipient addresses, must be of same length as amounts.
        /// Aliases of addresses are also accepted as input.
        #[arg(long, num_args(1..))]
        recipients: Vec<KeyIdentity>,
        /// The amounts to be paid, following the order of recipients.
        #[arg(long, num_args(1..))]
        amounts: Vec<u64>,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Pay all residual IOTA coins to the recipient with input coins, after
    /// deducting the gas cost. The input coins also include the coin for
    /// gas payment, so no extra gas coin is required.
    PayAllIota {
        /// The input coins to be used for pay recipients, including the gas
        /// coin.
        #[arg(long, num_args(1..))]
        input_coins: Vec<ObjectId>,
        /// The recipient address (or its alias if it's an address in the
        /// keystore).
        #[arg(long)]
        recipient: KeyIdentity,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Pay IOTA coins to recipients following specified amounts, with input
    /// coins. Length of recipients must be the same as that of amounts.
    /// The input coins also include the coin for gas payment, so no extra gas
    /// coin is required.
    PayIota {
        /// The input coins to be used for pay recipients, including the gas
        /// coin. If not provided, coins will be selected automatically which
        /// fulfill the requested amounts.
        #[arg(long, num_args(1..))]
        input_coins: Option<Vec<ObjectId>>,
        /// The recipient addresses, must be of same length as amounts.
        /// Aliases of addresses are also accepted as input.
        #[arg(long, num_args(1..))]
        recipients: Vec<KeyIdentity>,
        /// The amounts to be paid, following the order of recipients.
        #[arg(long, num_args(1..))]
        amounts: Vec<u64>,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Run a PTB from the provided args
    PTB(PTB),
    /// Publish Move modules
    Publish {
        /// Path to directory containing a Move package
        #[arg(name = "package_path", global = true, default_value = ".")]
        package_path: PathBuf,
        /// Package build options
        #[command(flatten)]
        build_config: MoveBuildConfig,
        /// Publish the package without checking whether dependency source code
        /// compiles to the on-chain bytecode.
        #[arg(long)]
        skip_dependency_verification: bool,
        /// Check that the dependency source code compiles to the on-chain
        /// bytecode before publishing the package (currently the
        /// default behavior)
        #[arg(long, conflicts_with = "skip_dependency_verification")]
        verify_deps: bool,
        /// Also publish transitive dependencies that have not already been
        /// published.
        #[arg(long)]
        with_unpublished_dependencies: bool,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Execute, dry-run, dev-inspect or otherwise inspect an already serialized
    /// transaction.
    SerializedTx {
        /// Base64-encoded BCS-serialized Transaction.
        tx_bytes: String,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Execute, dry-run, dev-inspect or otherwise inspect an already serialized
    /// transaction kind.
    SerializedTxKind {
        /// Base64-encoded BCS-serialized TransactionKind.
        tx_bytes: String,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Split a coin object into multiple coins.
    #[command(group(ArgGroup::new("split").required(true).args(&["amounts", "count"])))]
    SplitCoin {
        /// ID of the coin object to split
        #[arg(long)]
        coin_id: ObjectId,
        /// Specific amounts to split out from the coin, separated by space,
        /// e.g. `--amounts 1 2 1000000000` (1 NANO, 2 NANOS, 1 IOTA)
        #[arg(long, num_args(1..))]
        amounts: Option<Vec<u64>>,
        /// Count of equal-size coins to split into
        #[arg(long)]
        count: Option<u64>,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Switch active address and env (e.g. testnet, devnet, localnet, ...).
    Switch {
        /// An address to be used as the active address for subsequent
        /// commands. It accepts also the alias of the address.
        #[arg(long)]
        address: Option<KeyIdentity>,
        /// The alias of the env (e.g. testnet, devnet, localnet, ...) to be
        /// used for subsequent commands.
        #[arg(long)]
        env: Option<String>,
    },
    /// Get a transaction block with the effects, events and object changes of
    /// its execution
    #[command(name = "tx-block")]
    TransactionBlock {
        /// Digest of the transaction block
        #[arg(name = "digest")]
        digest: TransactionDigest,
    },
    /// Transfer object
    Transfer {
        /// Recipient address (or its alias if it's an address in the keystore)
        #[arg(long)]
        to: KeyIdentity,
        /// ID of the object to transfer
        #[arg(long)]
        object_id: ObjectId,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Upgrade Move modules
    Upgrade {
        /// Path to directory containing a Move package
        #[arg(name = "package_path", global = true, default_value = ".")]
        package_path: PathBuf,
        /// ID of the upgrade capability for the package being upgraded.
        #[arg(long, short = 'c')]
        upgrade_capability: ObjectId,
        /// Package build options
        #[command(flatten)]
        build_config: MoveBuildConfig,
        /// Verify package compatibility locally before publishing.
        #[arg(long)]
        verify_compatibility: bool,
        /// Upgrade the package without checking whether dependency source code
        /// compiles to the on-chain bytecode
        #[arg(long)]
        skip_dependency_verification: bool,
        /// Check that the dependency source code compiles to the on-chain
        /// bytecode before upgrading the package (currently the default
        /// behavior)
        #[arg(long, conflicts_with = "skip_dependency_verification")]
        verify_deps: bool,
        /// Also publish transitive dependencies that have not already been
        /// published.
        #[arg(long)]
        with_unpublished_dependencies: bool,
        #[command(flatten)]
        payment: PaymentArgs,
        #[command(flatten)]
        gas_data: GasDataArgs,
        #[command(flatten)]
        processing: TxProcessingArgs,
    },
    /// Run the bytecode verifier on the package
    VerifyBytecodeMeter {
        /// Path to directory containing a Move package, (defaults to the
        /// current directory)
        #[arg(name = "package", long, global = true)]
        package_path: Option<PathBuf>,
        /// Protocol version to use for the bytecode verifier (defaults to the
        /// latest protocol version)
        #[arg(name = "protocol-version", long)]
        protocol_version: Option<u64>,
        /// Paths to specific pre-compiled module bytecode to verify (instead of
        /// an entire package). Multiple modules can be verified by
        /// passing multiple --module flags. They will be treated as if
        /// they were one package (subject to the overall package limit).
        #[arg(name = "module", long, action = clap::ArgAction::Append, global = true)]
        module_paths: Vec<PathBuf>,
        /// Package build options
        #[command(flatten)]
        build_config: MoveBuildConfig,
    },
    /// Verify local Move packages against on-chain packages, and optionally
    /// their dependencies.
    VerifySource {
        /// Path to directory containing a Move package
        #[arg(name = "package_path", global = true, default_value = ".")]
        package_path: PathBuf,
        /// Package build options
        #[command(flatten)]
        build_config: MoveBuildConfig,
        /// Verify on-chain dependencies.
        #[arg(long)]
        verify_deps: bool,
        /// Don't verify source (only valid if --verify-deps is enabled).
        #[arg(long)]
        skip_source: bool,
        /// If specified, override the addresses for the package's own modules
        /// with this address. Only works for unpublished modules (whose
        /// addresses are currently 0x0).
        #[arg(long)]
        address_override: Option<ObjectId>,
    },
    /// Remove an existing address by its alias or hexadecimal string.
    /// Warning: removes the private key from the keystore with no way to
    /// recover it if it was not backed up.
    RemoveAddress { address: KeyIdentity },
}

/// Arguments used to provide coins for a gas payment
#[derive(Args, Debug, Default)]
pub struct PaymentArgs {
    /// IDs of gas objects to be used for gas payment. If none are provided,
    /// coins are selected automatically to cover the gas budget.
    #[arg(long, num_args(1..))]
    pub gas: Vec<ObjectId>,
}

impl PaymentArgs {
    /// Output the payment args as a vec of strings for CLI usage.
    pub fn into_args(self) -> Vec<String> {
        self.gas
            .into_iter()
            .map(|gas_id| format!("--gas {gas_id}"))
            .collect()
    }
}

/// Arguments related to setting gas data, apart from payment coins.
#[derive(Args, Debug, Default)]
pub struct GasDataArgs {
    /// An optional gas budget for this transaction (in NANOs). If gas budget is
    /// not provided, the tool will first perform a dry run to estimate the
    /// gas cost, and then it will execute the transaction. Please note that
    /// this incurs a small cost in performance due to the additional
    /// dry run call.
    #[arg(long)]
    pub gas_budget: Option<u64>,
    /// An optional gas price for this transaction (in NANOs). If gas price is
    /// not provided, the tool will use the current reference gas price from
    /// RPC.
    ///
    /// Transactions with a gas price lower than the reference will not be
    /// signed by enough validators to execute. Transactions accessing
    /// congested shared objects are prioritized by gas price, so setting a
    /// higher gas price higher than the reference can ensure the
    /// transaction accesses the shared object sooner.
    #[arg(long)]
    pub gas_price: Option<u64>,
    /// An optional field to specify a gas sponsor address. If provided, the gas
    /// owner is set to this address, rather than the transaction's sender.
    ///
    /// Note that if the CLI does not have access to the sponsor's keys, it will
    /// not be able to sign and execute transactions that have a sponsor
    /// set.
    #[arg(long)]
    pub gas_sponsor: Option<Address>,
}

impl GasDataArgs {
    /// Output the gas data args as a vec of strings for CLI usage.
    pub fn into_args(self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(gas_budget) = self.gas_budget {
            args.push(format!("--gas-budget {gas_budget}"));
        }
        if let Some(gas_price) = self.gas_price {
            args.push(format!("--gas-price {gas_price}"));
        }
        if let Some(gas_sponsor) = self.gas_sponsor {
            args.push(format!("--gas-sponsor @{gas_sponsor}"));
        }
        args
    }
}

/// Arguments specifying how to use a transaction after it has been built.
#[derive(Args, Debug, Default)]
#[command(group(ArgGroup::new("simulation").multiple(true).args(["dry_run", "dev_inspect"])))]
pub struct TxProcessingArgs {
    /// Compute the transaction digest and print it out, but do not execute the
    /// transaction.
    #[arg(long)]
    pub tx_digest: bool,
    /// Perform a dry run of the transaction, without executing it.
    #[arg(long)]
    pub dry_run: bool,
    /// Perform a dev inspect of the transaction, without executing it.
    #[arg(long)]
    pub dev_inspect: bool,
    /// Run the simulation locally through the Move VM instead of on the node.
    /// Requires --dry-run or --dev-inspect. Skips the node's transaction deny-list and uses the
    /// default signing verifier limits, so a transaction the node rejects can still succeed
    /// locally.
    #[arg(long, requires = "simulation")]
    pub local: bool,
    /// Instead of executing the transaction, serialize the bcs bytes of the
    /// unsigned transaction data (Transaction) using base64 encoding,
    /// and print out the string <TX_BYTES>. The string can be used to
    /// execute transaction with `iota client execute-signed-tx --tx-bytes
    /// <TX_BYTES>`.
    #[arg(long)]
    pub serialize_unsigned_transaction: bool,
    /// Instead of executing the transaction, serialize the bcs bytes of the
    /// signed transaction data (SenderSignedTransaction) using base64 encoding,
    /// and print out the string <SIGNED_TX_BYTES>. The string can be used
    /// to execute transaction with `iota client execute-combined-signed-tx
    /// --signed-tx-bytes <SIGNED_TX_BYTES>`.
    #[arg(long)]
    pub serialize_signed_transaction: bool,
    /// Set the transaction sender to this address. When not specified, the
    /// sender is inferred by finding the owner of the gas payment. Note
    /// that when setting this field, the transaction will fail to execute
    /// if the sender's private key is not in the keystore; similarly, it
    /// will fail when using this with `--serialize-signed-transaction` flag if
    /// the private key corresponding to this address is not in keystore.
    #[arg(long, required = false, value_parser)]
    pub sender: Option<Address>,
    /// Select which fields of the response to display.
    /// If not provided, all fields are displayed.
    /// The fields are: input, effects, events, object_changes,
    /// balance_changes.
    #[arg(long, required = false, num_args = 0.., value_parser = parse_display_option, default_value = "input,effects,events,object_changes,balance_changes")]
    pub display: HashSet<DisplayOption>,
    /// Auth input objects or primitive values for the Move authenticate
    /// function of the sender.
    #[arg(long, num_args = 1..)]
    pub auth_call_args: Option<Vec<String>>,
    /// Auth type arguments for the Move authenticate function of the sender.
    #[arg(long, num_args = 1..)]
    pub auth_type_args: Option<Vec<String>>,
    /// Auth input objects or primitive values for the Move authenticate
    /// function of the gas sponsor. Use this when the sponsor is an abstract
    /// account that must be authenticated via a `MoveAuthenticator`.
    #[arg(long, num_args = 1..)]
    pub sponsor_auth_call_args: Option<Vec<String>>,
    /// Auth type arguments for the Move authenticate function of the gas
    /// sponsor.
    #[arg(long, num_args = 1..)]
    pub sponsor_auth_type_args: Option<Vec<String>>,
}

impl TxProcessingArgs {
    /// Output the tx processing args as a vec of strings for CLI usage.
    pub fn into_args(self) -> Vec<String> {
        let mut args = Vec::new();
        if self.tx_digest {
            args.push("--tx-digest".to_string());
        }
        if self.dry_run {
            args.push("--dry-run".to_string());
        }
        if self.dev_inspect {
            args.push("--dev-inspect".to_string());
        }
        if self.local {
            args.push("--local".to_string());
        }
        if self.serialize_unsigned_transaction {
            args.push("--serialize-unsigned-transaction".to_string());
        }
        if self.serialize_signed_transaction {
            args.push("--serialize-signed-transaction".to_string());
        }
        if let Some(sender) = self.sender {
            args.push(format!("--sender @{sender}"));
        }
        if !self.display.is_empty() {
            let display_fields = self
                .display
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(",");
            args.push(format!("--display {display_fields}"));
        }
        args
    }
}

#[derive(Clone, Debug, Display, EnumString, Hash, Eq, PartialEq)]
#[strum(serialize_all = "snake_case")]
pub enum DisplayOption {
    Input,
    Effects,
    Events,
    ObjectChanges,
    BalanceChanges,
}

impl DisplayOption {
    /// Every section, i.e. the default when `--display` is not narrowed.
    pub fn all() -> HashSet<DisplayOption> {
        [
            DisplayOption::Input,
            DisplayOption::Effects,
            DisplayOption::Events,
            DisplayOption::ObjectChanges,
            DisplayOption::BalanceChanges,
        ]
        .into_iter()
        .collect()
    }
}

#[derive(serde::Deserialize)]
struct FaucetResponse {
    error: Option<String>,
}

impl IotaClientCommands {
    pub async fn execute(
        self,
        context: &mut WalletContext,
    ) -> Result<IotaClientCommandResult, anyhow::Error> {
        let ret = match self {
            IotaClientCommands::AddAccount { address, alias } => {
                let grpc_client = context.get_grpc_client().await?;

                let _auth_info = fetch_auth_info(&grpc_client, address).await?;

                context
                    .config_mut()
                    .keystore_mut()
                    .add_key(alias, StoredKey::Account(address))?;

                let alias = context.config().keystore().get_alias_by_address(&address)?;

                IotaClientCommandResult::AddAccount(AddAccountOutput { address, alias })
            }
            IotaClientCommands::RemoveAddress { address } => {
                let address = get_identity_address(Some(address), context).await?;

                if context.config().keystore().get_key(&address).is_ok() {
                    context.config_mut().keystore_mut().remove_key(&address)?;
                    if context
                        .config()
                        .active_address()
                        .is_some_and(|a| a == address)
                    {
                        context.config_mut().set_active_address(None);
                        context.config().save()?;
                    }
                } else {
                    bail!("Address \"{address}\" does not exist in keystore");
                }

                IotaClientCommandResult::RemoveAddress(address)
            }
            IotaClientCommands::Addresses { sort_by_alias } => {
                let active_address = context.active_address()?;
                let mut addresses = context
                    .config()
                    .keystore()
                    .addresses_with_alias()
                    .into_iter()
                    .map(|(address, alias)| {
                        // Unwrap is safe here because the address comes from iterating the keystore
                        let source = context
                            .config()
                            .keystore()
                            .get_key(address)
                            .unwrap()
                            .source()
                            .to_string();
                        (alias.alias.to_string(), *address, source)
                    })
                    .collect::<Vec<_>>();

                if sort_by_alias {
                    addresses.sort_by(|a, b| a.0.cmp(&b.0));
                }

                let output = AddressesOutput {
                    active_address,
                    addresses,
                };
                IotaClientCommandResult::Addresses(output)
            }
            IotaClientCommands::Balance {
                address,
                coin_type,
                with_coins,
            } => {
                let address = get_identity_address(address, context).await?;
                let client = context.get_grpc_client().await?;

                let mut query = client.coins(address);
                if let Some(ref coin_type) = coin_type {
                    let coin_type =
                        StructTag::from_str(coin_type).context("Cannot parse coin type")?;
                    query = query.coin_type(coin_type);
                }
                let coins = query.collect(None).await?.into_inner();

                // Pages are ordered by balance, so a coin whose balance changes
                // while they are read can come back on a later page. Keep the
                // last occurrence for each coin so it is not counted twice.
                let mut by_id = BTreeMap::new();
                for coin in coins {
                    by_id.insert(*coin.id(), coin);
                }

                let mut coins_by_type: BTreeMap<String, Vec<_>> = BTreeMap::new();
                for coin in by_id.into_values() {
                    coins_by_type
                        .entry(coin.coin_type().to_canonical_string(/* with_prefix */ true))
                        .or_default()
                        .push(coin);
                }

                let mut balances = Vec::with_capacity(coins_by_type.len());
                for (coin_type, coins) in coins_by_type {
                    // A failed `coin_info` request is an error (the balance would
                    // otherwise be mislabeled and scaled with the 9-decimals
                    // fallback); a coin that simply has no registered metadata
                    // comes back as `Ok` with `metadata: None`.
                    let metadata = match coins[0].coin_type().as_opt_struct_tag() {
                        Some(tag) => client.coin_info(tag.clone()).await?.into_inner().metadata,
                        None => None,
                    };
                    let (name, symbol, decimals, description, icon_url, id) = match &metadata {
                        Some(metadata) => (
                            metadata
                                .name
                                .clone()
                                .unwrap_or_else(|| "unknown".to_string()),
                            metadata
                                .symbol
                                .clone()
                                .unwrap_or_else(|| "unknown_symbol".to_string()),
                            metadata.decimals.unwrap_or(9) as u8,
                            metadata.description.clone().unwrap_or_default(),
                            metadata.icon_url.clone(),
                            metadata
                                .id
                                .as_ref()
                                .and_then(|id| ObjectId::try_from(id).ok()),
                        ),
                        None => (
                            "unknown".to_string(),
                            "unknown_symbol".to_string(),
                            9,
                            String::new(),
                            None,
                            None,
                        ),
                    };
                    balances.push(CoinTypeBalance {
                        coin_type,
                        name,
                        symbol,
                        decimals,
                        description,
                        icon_url,
                        id,
                        coins: coins
                            .iter()
                            .map(|coin| CoinBalance {
                                coin_object_id: *coin.id(),
                                balance: coin.balance(),
                            })
                            .collect(),
                    });
                }

                // Show IOTA first.
                let iota_type =
                    StructTag::new_gas().to_canonical_string(/* with_prefix */ true);
                balances.sort_by_key(|balance| balance.coin_type != iota_type);

                IotaClientCommandResult::Balance(balances, with_coins)
            }
            IotaClientCommands::DynamicFieldQuery { id, cursor, limit } => {
                let client = context.get_grpc_client().await?;
                let mut query = client
                    .dynamic_fields(id)
                    // `json_name` is a derived field the server fills only when the
                    // mask names it explicitly, so request it alongside `*`.
                    .read_mask([DynamicFieldField::ALL, DynamicFieldField::JSON_NAME])
                    .page_size(limit as u32);
                if let Some(cursor) = cursor {
                    // The server's page token is the BCS encoding of the
                    // (parent, cursor) object IDs; reproduce it so the
                    // `--cursor` flag keeps paging from a given field ID.
                    query = query.page_token(bytes::Bytes::from(bcs::to_bytes(&(id, cursor))?));
                }
                let page = query.await?.into_inner();
                let has_next_page = page.next_page_token.is_some();
                let next_cursor = page
                    .next_page_token
                    .as_ref()
                    .and_then(|token| bcs::from_bytes::<(ObjectId, ObjectId)>(token).ok())
                    .map(|(_parent, cursor)| cursor);
                // Skip an entry the node could only partly resolve (for example a
                // dynamic object field whose child was just deleted) rather than
                // failing the whole page, matching the JSON-RPC behavior.
                let data = page
                    .items
                    .iter()
                    .filter_map(|item| dynamic_field_entry(item).ok())
                    .collect::<Vec<_>>();
                IotaClientCommandResult::DynamicFieldQuery(DynamicFieldOutput {
                    has_next_page,
                    next_cursor,
                    data,
                })
            }
            IotaClientCommands::Upgrade {
                package_path,
                upgrade_capability,
                build_config,
                skip_dependency_verification,
                verify_deps,
                verify_compatibility,
                with_unpublished_dependencies,
                payment,
                gas_data,
                processing,
            } => {
                let sender = if let Some(sender) = processing.sender {
                    sender
                } else {
                    context.infer_sender(&payment.gas).await?
                };
                let grpc_client = context.get_grpc_client().await?;
                let chain_id = fetch_chain_id(&grpc_client).await.ok();

                check_protocol_version_and_warn(&grpc_client).await?;

                if !package_path.exists() {
                    bail!("Package path '{}' does not exist", package_path.display());
                }

                let package_path =
                    package_path
                        .canonicalize()
                        .map_err(|e| IotaError::ModulePublishFailure {
                            error: format!("Failed to canonicalize package path: {e}"),
                        })?;
                let build_config = resolve_lock_file_path(build_config, Some(&package_path))?;
                let previous_id = if let Some(ref chain_id) = chain_id {
                    iota_package_management::set_package_id(
                        &package_path,
                        build_config.install_dir.clone(),
                        chain_id,
                        Address::ZERO,
                    )?
                } else {
                    None
                };
                let env_alias = context.active_env().map(|e| e.alias().clone()).ok();
                let verify =
                    check_dep_verification_flags(skip_dependency_verification, verify_deps)?;
                let upgrade_result = upgrade_package(
                    &grpc_client,
                    build_config.clone(),
                    &package_path,
                    upgrade_capability,
                    with_unpublished_dependencies,
                    !verify,
                    env_alias,
                )
                .await;

                // Restore original ID, then check result.
                if let (Some(chain_id), Some(previous_id)) = (&chain_id, previous_id) {
                    let _ = iota_package_management::set_package_id(
                        &package_path,
                        build_config.install_dir.clone(),
                        chain_id,
                        previous_id,
                    )?;
                }

                let (upgrade_policy, compiled_package) =
                    upgrade_result.map_err(|e| anyhow!("{e}"))?;

                let package_data = MovePackageData::new(
                    compiled_package.get_package_bytes(with_unpublished_dependencies),
                    compiled_package.get_published_dependencies_ids(),
                );
                let package_id = compiled_package.published_at.clone()?;

                if verify_compatibility {
                    let protocol_version = fetch_network_build_config(&grpc_client)
                        .await?
                        .protocol_version;

                    ensure!(
                        ProtocolVersion::MAX >= protocol_version,
                        "On-chain protocol version ({}) is ahead of the latest known version ({}) in the CLI.\
                        Please update the CLI to the latest version if you want to use --verify-compatibility flag.",
                        protocol_version.as_u64(),
                        ProtocolVersion::MAX.as_u64()
                    );

                    let protocol_config = ProtocolConfig::get_for_version(
                        protocol_version,
                        match chain_id
                            .as_ref()
                            .and_then(ChainIdentifier::from_chain_short_id)
                        {
                            Some(chain_id) => chain_id.chain(),
                            None => Chain::Unknown,
                        },
                    );

                    check_compatibility(
                        &grpc_client,
                        package_id,
                        compiled_package,
                        package_path,
                        upgrade_policy,
                        protocol_config,
                    )
                    .await?;
                }

                let mut builder = grpc_client.transaction_builder(sender);
                builder.upgrade_package(
                    package_id,
                    package_data,
                    upgrade_capability,
                    upgrade_policy,
                );
                let tx_kind = builder.finish_kind().await?;

                let result = dry_run_or_execute_or_serialize(
                    sender,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?;

                if let IotaClientCommandResult::ExecutedTransaction(ref out) = result {
                    if let Err(e) = update_lock_file(
                        context,
                        LockCommand::Upgrade,
                        build_config.install_dir,
                        build_config.lock_file,
                        &out.executed,
                    )
                    .await
                    {
                        eprintln!(
                            "{} {e}",
                            "Warning: Issue while updating `Move.lock` for published package."
                                .bold()
                                .yellow()
                        )
                    };
                };
                result
            }
            IotaClientCommands::Publish {
                package_path,
                build_config,
                skip_dependency_verification,
                verify_deps,
                with_unpublished_dependencies,
                payment,
                gas_data,
                processing,
            } => {
                if build_config.test_mode {
                    return Err(IotaError::ModulePublishFailure {
                        error:
                            "The `publish` subcommand should not be used with the `--test` flag\n\
                            \n\
                            Code in published packages must not depend on test code.\n\
                            In order to fix this and publish the package without `--test`, \
                            remove any non-test dependencies on test-only code.\n\
                            You can ensure all test-only dependencies have been removed by \
                            compiling the package normally with `iota move build`."
                                .to_string(),
                    }
                    .into());
                }

                let sender = if let Some(sender) = processing.sender {
                    sender
                } else {
                    context.infer_sender(&payment.gas).await?
                };
                let grpc_client = context.get_grpc_client().await?;
                let chain_id = fetch_chain_id(&grpc_client).await.ok();

                check_protocol_version_and_warn(&grpc_client).await?;

                if !package_path.exists() {
                    bail!("Package path '{}' does not exist", package_path.display());
                }

                let package_path =
                    package_path
                        .canonicalize()
                        .map_err(|e| IotaError::ModulePublishFailure {
                            error: format!("Failed to canonicalize package path: {e}"),
                        })?;
                let build_config = resolve_lock_file_path(build_config, Some(&package_path))?;
                let previous_id = if let Some(ref chain_id) = chain_id {
                    iota_package_management::set_package_id(
                        &package_path,
                        build_config.install_dir.clone(),
                        chain_id,
                        Address::ZERO,
                    )?
                } else {
                    None
                };
                let verify =
                    check_dep_verification_flags(skip_dependency_verification, verify_deps)?;
                let compile_result = compile_package(
                    &grpc_client,
                    build_config.clone(),
                    &package_path,
                    with_unpublished_dependencies,
                    !verify,
                )
                .await;
                // Restore original ID, then check result.
                if let (Some(chain_id), Some(previous_id)) = (chain_id, previous_id) {
                    let _ = iota_package_management::set_package_id(
                        &package_path,
                        build_config.install_dir.clone(),
                        &chain_id,
                        previous_id,
                    )?;
                }

                let compiled_package = compile_result?;
                let package_data = MovePackageData::new(
                    compiled_package.get_package_bytes(with_unpublished_dependencies),
                    compiled_package.get_published_dependencies_ids(),
                );

                let mut builder = grpc_client.transaction_builder(sender);
                let upgrade_cap = builder.publish_package(package_data).result();
                builder.transfer_objects(sender, [upgrade_cap]);
                let tx_kind = builder.finish_kind().await?;

                let result = dry_run_or_execute_or_serialize(
                    sender,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?;

                if let IotaClientCommandResult::ExecutedTransaction(ref out) = result {
                    if let Err(e) = update_lock_file(
                        context,
                        LockCommand::Publish,
                        build_config.install_dir,
                        build_config.lock_file,
                        &out.executed,
                    )
                    .await
                    {
                        eprintln!(
                            "{} {e}",
                            "Warning: Issue while updating `Move.lock` for published package."
                                .bold()
                                .yellow()
                        )
                    };
                };
                result
            }
            IotaClientCommands::VerifyBytecodeMeter {
                protocol_version,
                module_paths,
                package_path,
                build_config,
            } => {
                let grpc_client = context.get_grpc_client().await?;
                let protocol_version =
                    protocol_version.map_or(ProtocolVersion::MAX, ProtocolVersion::new);
                let protocol_config =
                    ProtocolConfig::get_for_version(protocol_version, Chain::Unknown);
                let protocol_build_config = ProtocolBuildConfig::from(&protocol_config);

                let registry = &Registry::new();
                let bytecode_verifier_metrics = Arc::new(BytecodeVerifierMetrics::new(registry));

                let (pkg_name, modules) = match (module_paths, package_path) {
                    (paths, Some(_)) if !paths.is_empty() => {
                        bail!("Cannot specify both a module path and a package path")
                    }

                    (paths, None) if !paths.is_empty() => {
                        let mut modules = Vec::with_capacity(paths.len());
                        for path in paths {
                            let module_bytes =
                                fs::read(path).context("Failed to read module file")?;
                            let module = CompiledModule::deserialize_with_defaults(&module_bytes)
                                .context("Failed to deserialize module")?;
                            modules.push(module);
                        }
                        ("<unknown>".to_string(), modules)
                    }

                    (_, package_path) => {
                        let package_path = package_path.unwrap_or_else(|| PathBuf::from("."));
                        let package = compile_package_simple(
                            &grpc_client,
                            build_config,
                            &package_path,
                            None,
                            &protocol_build_config,
                        )
                        .await?;
                        let name = package
                            .package
                            .compiled_package_info
                            .package_name
                            .to_string();
                        (name, package.get_modules().cloned().collect())
                    }
                };

                let limits = VerifierSigningConfig::default();
                let mut verifier = iota_execution::verifier(
                    &protocol_config,
                    protocol_config.verifier_config(Some(limits.limits_for_signing())),
                    &bytecode_verifier_metrics,
                );

                println!(
                    "Running bytecode verifier for {} module{}",
                    modules.len(),
                    if modules.len() != 1 { "s" } else { "" },
                );

                let mut meter = AccumulatingMeter::new();
                verifier.meter_compiled_modules(&protocol_config, &modules, &mut meter)?;

                let mut used_ticks = meter.accumulator(Scope::Package).clone();
                used_ticks.name = pkg_name;

                let meter_config = VerifierSigningConfig::default().meter_config_for_signing();

                let exceeded = matches!(
                    meter_config.max_per_pkg_meter_units,
                    Some(allowed_ticks) if allowed_ticks < used_ticks.max_ticks(Scope::Package)
                ) || matches!(
                    meter_config.max_per_mod_meter_units,
                    Some(allowed_ticks) if allowed_ticks < used_ticks.max_ticks(Scope::Module)
                ) || matches!(
                    meter_config.max_per_fun_meter_units,
                    Some(allowed_ticks) if allowed_ticks < used_ticks.max_ticks(Scope::Function)
                );

                IotaClientCommandResult::VerifyBytecodeMeter {
                    success: !exceeded,
                    max_package_ticks: meter_config.max_per_pkg_meter_units,
                    max_module_ticks: meter_config.max_per_mod_meter_units,
                    max_function_ticks: meter_config.max_per_fun_meter_units,
                    used_ticks,
                }
            }
            IotaClientCommands::Object { id, bcs } => {
                let client = context.get_grpc_client().await?;
                let proto_object = client
                    .objects([id])
                    .read_mask([ObjectField::BCS, ObjectField::JSON, ObjectField::DISPLAY])
                    .await?
                    .into_inner()
                    .into_iter()
                    .next()
                    .ok_or_else(|| anyhow!("object {id} not found"))??;
                let object = proto_object.object()?;
                if !bcs {
                    // The node renders the Move contents and Display from its
                    // index, so the parsed content and display are shown without
                    // decoding the type layout client-side.
                    let display = proto_object
                        .display()
                        .ok()
                        .map(crate::object_response::display_response_from_proto);
                    IotaClientCommandResult::Object(object, proto_object.json().ok(), display)
                } else {
                    IotaClientCommandResult::RawObject(object)
                }
            }
            IotaClientCommands::TransactionBlock { digest } => {
                let client = context.get_grpc_client().await?;
                let executed = client
                    .transactions([digest])
                    .read_mask([
                        TransactionField::TRANSACTION_DIGEST,
                        TransactionField::TRANSACTION_BCS,
                        TransactionField::SIGNATURES,
                        TransactionField::EFFECTS_BCS,
                        TransactionField::EVENTS_EVENTS_BCS,
                        TransactionField::EVENTS_EVENTS_PACKAGE_ID,
                        TransactionField::EVENTS_EVENTS_MODULE,
                        TransactionField::EVENTS_EVENTS_SENDER,
                        TransactionField::EVENTS_EVENTS_EVENT_TYPE,
                        TransactionField::EVENTS_EVENTS_BCS_CONTENTS,
                        TransactionField::EVENTS_EVENTS_JSON_CONTENTS,
                        TransactionField::OBJECT_CHANGES,
                        TransactionField::BALANCE_CHANGES,
                        TransactionField::CHECKPOINT,
                        TransactionField::TIMESTAMP,
                    ])
                    .await?
                    .into_inner()
                    .into_iter()
                    .next()
                    .ok_or_else(|| anyhow!("transaction {digest} not found"))??;
                IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
                    executed: Box::new(executed),
                    sections: DisplayOption::all(),
                })
            }
            IotaClientCommands::Call {
                package,
                module,
                function,
                type_args,
                args,
                payment,
                gas_data,
                processing,
            } => {
                // Convert all numeric input to String, this will allow number input from the
                // CLI without failing IotaJSON's checks.
                let args = args
                    .into_iter()
                    .map(|value| {
                        IotaJsonValue::new(convert_number_to_string(value.to_json_value()))
                    })
                    .collect::<Result<_, _>>()?;

                let type_args = type_args
                    .into_iter()
                    .map(|arg| arg.into())
                    .collect::<Vec<_>>();

                let client = context.get_client().await?;

                let tx_kind = client
                    .transaction_builder()
                    .move_call_tx_kind(package, &module, &function, type_args, args)
                    .await?;

                let sender = if let Some(sender) = processing.sender {
                    sender
                } else {
                    context.infer_sender(&payment.gas).await?
                };

                dry_run_or_execute_or_serialize(
                    sender,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::Transfer {
                to,
                object_id,
                payment,
                gas_data,
                processing,
            } => {
                let signer = context.get_object_owner(&object_id).await?;
                let to = get_identity_address(Some(to), context).await?;
                let client = context.get_grpc_client().await?;
                let mut builder = client.transaction_builder(signer);
                builder.transfer_objects(to, [object_id]);
                let tx_kind = builder.finish_kind().await?;

                dry_run_or_execute_or_serialize(
                    signer,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::Pay {
                input_coins,
                recipients,
                amounts,
                payment,
                gas_data,
                processing,
            } => {
                ensure!(
                    !input_coins.is_empty(),
                    "Pay transaction requires a non-empty list of input coins"
                );
                ensure!(
                    !recipients.is_empty(),
                    "Pay transaction requires a non-empty list of recipient addresses"
                );
                ensure!(
                    recipients.len() == amounts.len(),
                    format!(
                        "Found {} recipient addresses, but {} recipient amounts",
                        recipients.len(),
                        amounts.len()
                    ),
                );
                ensure!(
                    !payment.gas.iter().any(|gas| input_coins.contains(gas)),
                    "Gas coin is in input coins of `pay` command, use `pay-iota` instead!"
                );

                let recipients = futures::stream::iter(recipients)
                    .then(|x| async { get_identity_address(Some(x), context).await })
                    .try_collect::<Vec<Address>>()
                    .await?;
                let signer = context.get_object_owner(&input_coins[0]).await?;
                let client = context.get_grpc_client().await?;
                let mut builder = client.transaction_builder(signer);
                builder.pay(input_coins.clone(), recipients.into_iter().zip(amounts));
                let tx_kind = builder.finish_kind().await?;

                dry_run_or_execute_or_serialize(
                    signer,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::PayIota {
                input_coins,
                recipients,
                amounts,
                mut gas_data,
                processing,
            } => {
                ensure!(
                    !input_coins.as_ref().is_some_and(|v| v.is_empty()),
                    "PayIota transaction requires a non-empty list of input coins"
                );
                ensure!(
                    !recipients.is_empty(),
                    "PayIota transaction requires a non-empty list of recipient addresses"
                );
                ensure!(
                    recipients.len() == amounts.len(),
                    format!(
                        "Found {} recipient addresses, but {} recipient amounts",
                        recipients.len(),
                        amounts.len()
                    ),
                );

                let recipients = futures::stream::iter(recipients)
                    .then(|x| async { get_identity_address(Some(x), context).await })
                    .try_collect::<Vec<Address>>()
                    .await?;
                let signer =
                    get_identity_address(processing.sender.map(Into::into), context).await?;
                let client = context.get_grpc_client().await?;
                let mut builder = client.transaction_builder(signer);
                builder.pay_iota(recipients.into_iter().zip(amounts.iter().copied()));
                let tx_kind = builder.finish_kind().await?;

                let input_coins = if let Some(coins) = input_coins {
                    coins
                } else {
                    // Estimate the gas cost if needed
                    let gas_budget = if let Some(gas_budget) = gas_data.gas_budget {
                        gas_budget
                    } else if processing.local {
                        estimate_local_gas_budget(context, signer, tx_kind.clone()).await?
                    } else {
                        let gas_price = context.get_reference_gas_price().await?;
                        estimate_gas_budget(
                            context,
                            signer,
                            tx_kind.clone(),
                            gas_price,
                            Vec::new(),
                            None,
                        )
                        .await?
                    };
                    // Ensure that we do not need to estimate again later
                    gas_data.gas_budget = Some(gas_budget);
                    select_coins_for_amount(
                        amounts.iter().sum::<u64>() + gas_budget,
                        signer,
                        context,
                    )
                    .await?
                };

                dry_run_or_execute_or_serialize(
                    signer,
                    tx_kind,
                    context,
                    input_coins,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::PayAllIota {
                input_coins,
                recipient,
                gas_data,
                processing,
            } => {
                ensure!(
                    !input_coins.is_empty(),
                    "PayAllIota transaction requires a non-empty list of input coins"
                );
                let recipient = get_identity_address(Some(recipient), context).await?;
                let signer = context.get_object_owner(&input_coins[0]).await?;
                let client = context.get_grpc_client().await?;
                let mut builder = client.transaction_builder(signer);
                builder.transfer_objects(recipient, [unresolved::Argument::Gas]);
                let tx_kind = builder.finish_kind().await?;

                dry_run_or_execute_or_serialize(
                    signer,
                    tx_kind,
                    context,
                    input_coins,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::Objects { address } => {
                let address = get_identity_address(address, context).await?;
                let client = context.get_grpc_client().await?;
                let objects = client
                    .owned_objects(address)
                    .read_mask([
                        OwnedObjectField::BCS,
                        OwnedObjectField::JSON,
                        OwnedObjectField::DISPLAY,
                    ])
                    .collect(None)
                    .await?
                    .into_inner()
                    .into_iter()
                    .map(|proto_object| {
                        let object = proto_object.object()?;
                        let content = proto_object.json().ok();
                        let display = proto_object
                            .display()
                            .ok()
                            .map(crate::object_response::display_response_from_proto);
                        Ok::<_, anyhow::Error>(OwnedObject {
                            object,
                            content,
                            display,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                // Coins are ordered by balance, so a coin whose balance changes
                // while the pages are read can come back on a later page, with
                // a higher version.
                let objects = newest_versions(objects, |entry| {
                    let object_ref = entry.object.object_ref();
                    Some((*object_ref.object_id(), object_ref.version()))
                });
                IotaClientCommandResult::Objects(objects)
            }
            IotaClientCommands::NewAddress {
                key_scheme,
                alias,
                derivation_path,
                word_length,
            } => {
                let (address, phrase, scheme) = context
                    .config_mut()
                    .keystore_mut()
                    .generate_and_add_new_key(
                        key_scheme,
                        alias.clone(),
                        derivation_path,
                        word_length,
                    )?;

                let alias = match alias {
                    Some(x) => x,
                    None => context.config().keystore().get_alias_by_address(&address)?,
                };

                if context.config().active_address().is_none() {
                    context.config_mut().set_active_address(address);
                    context.config().save()?;
                }
                let key = context
                    .config()
                    .keystore()
                    .get_key(&address)
                    .map(Key::from)
                    .expect("missing generated key");

                IotaClientCommandResult::NewAddress(NewAddressOutput {
                    alias,
                    address,
                    public_base64_key: key.public_base64_key.unwrap(),
                    public_base64_key_with_flag: key.public_base64_key_with_flag.unwrap(),
                    key_scheme: scheme,
                    recovery_phrase: phrase,
                })
            }
            IotaClientCommands::Gas { address } => {
                let address = get_identity_address(address, context).await?;
                let coins = context
                    .gas_objects(address)
                    .await?
                    .iter()
                    // Ok to unwrap() since `get_gas_objects` guarantees gas
                    .map(|(balance, object)| {
                        GasCoin::new(*object.object_ref().object_id(), *balance)
                    })
                    .collect();
                IotaClientCommandResult::Gas(coins)
            }
            IotaClientCommands::Faucet { address, url } => {
                let address = get_identity_address(address, context).await?;
                let url = if let Some(url) = url {
                    url
                } else {
                    let active_env = context.active_env().map_err(|_| {
                        anyhow::anyhow!(
                            "No URL for faucet was provided and there is no active network."
                        )
                    })?;

                    let faucet_url = if let Some(faucet_url) = active_env.faucet() {
                        faucet_url
                    } else {
                        match active_env.rpc().as_str() {
                            IOTA_DEVNET_URL => IOTA_DEVNET_GAS_URL,
                            IOTA_TESTNET_URL => IOTA_TESTNET_GAS_URL,
                            IOTA_LOCAL_NETWORK_URL | IOTA_LOCAL_NETWORK_URL_0 => {
                                IOTA_LOCAL_NETWORK_GAS_URL
                            }
                            _ => bail!(
                                "Cannot recognize the active network. Please provide the gas faucet full URL."
                            ),
                        }
                    };
                    faucet_url.to_string()
                };
                request_tokens_from_faucet(address, url).await?;
                IotaClientCommandResult::NoOutput
            }
            IotaClientCommands::ChainIdentifier => {
                let client = context.get_grpc_client().await?;
                let ci = fetch_chain_id(&client).await?;
                IotaClientCommandResult::ChainIdentifier(ci)
            }
            IotaClientCommands::SplitCoin {
                coin_id,
                amounts,
                count,
                payment,
                gas_data,
                processing,
            } => {
                match (amounts.as_ref(), count) {
                    (None, None) => bail!("You must use one of amounts or count options."),
                    (Some(_), Some(_)) => bail!("Cannot specify both amounts and count."),
                    (None, Some(0)) | (None, Some(1)) => {
                        bail!("Coin split count must be greater than 1.")
                    }
                    _ => { /*no_op*/ }
                }

                let signer = context.get_object_owner(&coin_id).await?;
                let client = context.get_grpc_client().await?;
                // Two coins are enough to tell a lone coin from several
                let iota_coins = client
                    .coins(signer)
                    .coin_type(StructTag::new_gas())
                    .page_size(2)
                    .await?
                    .into_inner();

                // The coin being split cannot also pay for gas, so if it is the
                // signer's only IOTA coin the split has to come out of the gas coin
                let split_from_gas = iota_coins.items.len() == 1
                    && iota_coins.next_page_token.is_none()
                    && iota_coins.items[0].id() == &coin_id;

                let mut builder = client.transaction_builder(signer);
                let (coin, coin_type) = if split_from_gas {
                    (
                        builder.apply_argument(unresolved::Argument::Gas),
                        TypeTag::Struct(Box::new(StructTag::new_gas())),
                    )
                } else {
                    // Resolved here rather than by the builder, so that the
                    // transaction pins the version the coin type was read from
                    let (coin_ref, coin_type) = grpc_coin(&client, coin_id).await?;
                    (builder.apply_argument(coin_ref), coin_type)
                };

                if let Some(amounts) = amounts {
                    builder
                        .move_call(
                            ObjectId::FRAMEWORK,
                            Identifier::PAY_MODULE.as_str(),
                            PAY_SPLIT_VEC_FUNC_NAME.as_str(),
                        )
                        .type_tags([coin_type])
                        .arguments((coin, amounts));
                } else if let Some(count) = count {
                    builder
                        .move_call(
                            ObjectId::FRAMEWORK,
                            Identifier::PAY_MODULE.as_str(),
                            PAY_SPLIT_N_FUNC_NAME.as_str(),
                        )
                        .type_tags([coin_type])
                        .arguments((coin, count));
                } else {
                    unreachable!("amounts or count must be provided")
                }
                let tx_kind = builder.finish_kind().await?;

                dry_run_or_execute_or_serialize(
                    signer,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::MergeCoin {
                primary_coin,
                coin_to_merge,
                payment,
                gas_data,
                processing,
            } => {
                let signer = context.get_object_owner(&primary_coin).await?;
                let client = context.get_grpc_client().await?;

                let mut builder = client.transaction_builder(signer);
                builder.merge_coins(primary_coin, [coin_to_merge]);
                let tx_kind = builder.finish_kind().await?;

                dry_run_or_execute_or_serialize(
                    signer,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::SerializedTx {
                tx_bytes,
                processing,
            } => {
                let Ok(tx) = Transaction::from_base64(&tx_bytes) else {
                    bail!("Failed to parse --tx-bytes as Transaction");
                };

                let sender = tx.sender();
                let gas_payment = tx.gas().to_owned();
                let gas_data = GasDataArgs {
                    gas_budget: Some(tx.gas_budget()),
                    gas_price: Some(tx.gas_price()),
                    gas_sponsor: Some(tx.gas_owner()),
                };
                let tx_kind = tx.into_kind();

                dry_run_or_execute_or_serialize(
                    sender,
                    tx_kind,
                    context,
                    gas_payment,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::SerializedTxKind {
                tx_bytes,
                payment,
                gas_data,
                processing,
            } => {
                let Ok(tx_kind) = TransactionKind::from_base64(&tx_bytes) else {
                    bail!("Failed to parse --tx-bytes as TransactionKind");
                };

                let sender = if let Some(sender) = processing.sender {
                    sender
                } else {
                    context.infer_sender(&payment.gas).await?
                };

                dry_run_or_execute_or_serialize(
                    sender,
                    tx_kind,
                    context,
                    payment.gas,
                    gas_data,
                    processing,
                )
                .await?
            }
            IotaClientCommands::Switch { address, env } => {
                let mut addr = None;

                if address.is_none() && env.is_none() {
                    bail!("No address, an alias, or env specified. Please specify one.");
                }

                if let Some(address) = address {
                    let address = get_identity_address(Some(address), context).await?;
                    if !context.config().keystore().addresses().contains(&address) {
                        bail!("Address {address} not managed by wallet");
                    }
                    context.config_mut().set_active_address(address);
                    addr = Some(address.to_string());
                }

                if let Some(ref env) = env {
                    Self::switch_env(context.config_mut(), env)?;
                }
                context.config().save()?;
                IotaClientCommandResult::Switch(SwitchResponse { address: addr, env })
            }
            IotaClientCommands::ActiveAddress => {
                IotaClientCommandResult::ActiveAddress(context.active_address().ok())
            }
            IotaClientCommands::ExecuteSignedTx {
                tx_bytes,
                signatures,
            } => {
                let data = Transaction::from_base64(&tx_bytes).map_err(|_| anyhow!("Failed to parse tx bytes, check if it matches the output of iota client commands with --serialize-unsigned-transaction"))?;

                let mut sigs = Vec::new();
                for sig in signatures {
                    sigs.push(
                        UserSignature::from_base64(&sig)
                            .map_err(|_| anyhow!("Invalid user signature"))?,
                    );
                }
                let transaction = TransactionEnvelope::from_user_sig_data(data, sigs);

                let executed = context.execute_transaction_may_fail(transaction).await?;
                IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
                    executed: Box::new(executed),
                    sections: DisplayOption::all(),
                })
            }
            IotaClientCommands::ExecuteCombinedSignedTx { signed_tx_bytes } => {
                let tx = SenderSignedTransaction::from_base64(&signed_tx_bytes).map_err(|_| anyhow!("Failed to parse SenderSignedTransaction bytes, check if it matches the output of iota client commands with --serialize-signed-transaction"))?;
                let transaction = Envelope::<SenderSignedTransaction, EmptySignInfo>::new(tx);
                let executed = context.execute_transaction_may_fail(transaction).await?;
                IotaClientCommandResult::ExecutedTransaction(ExecutedTransactionOutput {
                    executed: Box::new(executed),
                    sections: DisplayOption::all(),
                })
            }
            IotaClientCommands::Sign {
                address,
                data,
                intent,
                auth_call_args,
                auth_type_args,
            } => {
                let address = get_identity_address_from_keystore(
                    address,
                    context.config_mut().keystore_mut(),
                )?;
                let intent = intent.unwrap_or_else(Intent::iota_transaction);
                let msg = Transaction::from_base64(&data)
                    .map_err(|e| anyhow!("Cannot deserialize data as Transaction {e}"))?;
                let intent_msg = IntentMessage::new(intent, msg.clone());
                let raw_intent_msg: String = Base64::encode(bcs::to_bytes(&intent_msg)?);
                let digest = intent_msg.signing_digest();

                let iota_signature = if auth_call_args.is_some() || auth_type_args.is_some() {
                    let client = context.get_client().await?;
                    let grpc_client = context.get_grpc_client().await?;
                    create_move_authenticator_signature(
                        &client,
                        &grpc_client,
                        address,
                        auth_call_args.as_ref(),
                        auth_type_args.as_ref(),
                    )
                    .await?
                } else {
                    UserSignature::Simple(
                        sign_secure(
                            context.config_mut().keystore_mut(),
                            &address,
                            &intent_msg.value,
                            intent_msg.intent,
                        )
                        .await?,
                    )
                };

                IotaClientCommandResult::Sign(SignData {
                    iota_address: address,
                    raw_tx_data: data,
                    intent,
                    raw_intent_msg,
                    digest: Base64::encode(digest),
                    iota_signature: iota_signature.to_base64(),
                })
            }
            IotaClientCommands::NewEnv {
                alias,
                rpc,
                graphql,
                grpc,
                basic_auth,
                faucet,
            } => {
                if context.config().get_env(&alias).is_some() {
                    warn!("Environment config with name [{alias}] already exists.");
                }
                let env = IotaEnv::new(alias, rpc)
                    .with_graphql(graphql)
                    .with_grpc(grpc)
                    .with_basic_auth(basic_auth)
                    .with_faucet(faucet);

                // Check urls are valid and server is reachable
                env.create_rpc_client(None, None).await?;
                context.config_mut().set_env(env.clone());
                context.config().save()?;
                IotaClientCommandResult::NewEnv(env)
            }
            IotaClientCommands::ActiveEnv => IotaClientCommandResult::ActiveEnv(
                context.active_env().ok().map(|e| e.alias().clone()),
            ),
            IotaClientCommands::Envs => IotaClientCommandResult::Envs(
                context.config().envs().clone(),
                context.active_env().ok().map(|e| e.alias().clone()),
            ),
            IotaClientCommands::VerifySource {
                package_path,
                mut build_config,
                verify_deps,
                skip_source,
                address_override,
            } => {
                let mode = match (!skip_source, verify_deps, address_override) {
                    (false, false, _) => {
                        bail!("Source skipped and not verifying deps: Nothing to verify.")
                    }

                    (false, true, _) => ValidationMode::deps(),
                    (true, false, None) => ValidationMode::root(),
                    (true, true, None) => ValidationMode::root_and_deps(),
                    (true, false, Some(at)) => ValidationMode::root_at(at.into()),
                    (true, true, Some(at)) => ValidationMode::root_and_deps_at(at.into()),
                };

                build_config.implicit_dependencies = implicit_deps(latest_system_packages());
                let build_config = resolve_lock_file_path(build_config, Some(&package_path))?;
                let grpc_client = context.get_grpc_client().await?;
                let chain_id = fetch_chain_id(&grpc_client).await?;
                let network_build_config = fetch_network_build_config(&grpc_client).await?;
                let compiled_package = BuildConfig {
                    config: build_config,
                    run_bytecode_verifier: true,
                    print_diags_to_stderr: true,
                    chain_id: Some(chain_id),
                    protocol_build_config: network_build_config.protocol_build_config,
                }
                .build(&package_path)?;

                BytecodeSourceVerifier::new(&grpc_client)
                    .verify(&compiled_package, mode)
                    .await?;

                IotaClientCommandResult::VerifySource
            }
            IotaClientCommands::PTB(ptb) => match ptb.execute(context).await? {
                PTBCommandResult::CommandResult(iota_client_command_result) => {
                    *iota_client_command_result
                }
                res => {
                    let s = res.to_styled_str();
                    println!("{}", s.ansi());
                    IotaClientCommandResult::NoOutput
                }
            },
        };
        Ok(ret)
    }

    pub fn switch_env(config: &mut IotaClientConfig, env: &str) -> Result<(), anyhow::Error> {
        ensure!(
            config.get_env(env).is_some(),
            "Environment config not found for [{env:?}], add new environment config using the `iota client new-env` command."
        );
        config.set_active_env(env.to_owned());
        Ok(())
    }
}

/// Process the `--skip-dependency-verification` and `--verify-dependencies`
/// flags for a publish or upgrade command. Prints deprecation warnings as
/// appropriate and returns true if the dependencies should be verified
fn check_dep_verification_flags(
    skip_dependency_verification: bool,
    verify_dependencies: bool,
) -> anyhow::Result<bool> {
    match (skip_dependency_verification, verify_dependencies) {
        (true, true) => bail!(
            "[error]: --skip-dependency-verification and --verify-deps are mutually exclusive"
        ),

        (false, false) => {
            eprintln!(
                "{}: Dependency sources are no longer verified automatically during publication and upgrade. \
                You can pass the `--verify-deps` option if you would like to verify them as part of publication or upgrade.",
                "[Note]".bold().yellow()
            );
        }

        (true, false) => {
            eprintln!(
                "{}: Dependency sources are no longer verified automatically during publication and upgrade, \
                so the `--skip-dependency-verification` flag is no longer necessary.",
                "[Warning]".bold().yellow()
            );
        }

        (false, true) => {}
    }
    Ok(verify_dependencies)
}

/// Protocol parameters needed to compile a Move package, read from the network
/// over gRPC.
pub(crate) struct NetworkBuildConfig {
    pub protocol_version: ProtocolVersion,
    pub protocol_build_config: ProtocolBuildConfig,
    pub min_move_binary_format_version: Option<u32>,
    pub move_binary_format_version: Option<u32>,
}

/// Reads the chain identifier (the short, 4-byte hex form) over gRPC.
pub(crate) async fn fetch_chain_id(grpc_client: &GrpcClient) -> Result<String, anyhow::Error> {
    let chain_id = grpc_client
        .service_info()
        .read_mask(ServiceInfoField::CHAIN_ID)
        .await?
        .into_inner()
        .chain_id
        .ok_or_else(|| anyhow!("node did not return a chain identifier"))?
        .digest()?;
    // The chain identifier is the first four bytes of the genesis checkpoint
    // digest, hex-encoded.
    Ok(chain_id.bytes()[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Reads the network's protocol config over gRPC and maps it to the parameters
/// needed to compile a Move package.
pub(crate) async fn fetch_network_build_config(
    grpc_client: &GrpcClient,
) -> Result<NetworkBuildConfig, anyhow::Error> {
    let epoch = grpc_client
        .epoch()
        .read_mask([
            EpochField::PROTOCOL_CONFIG_PROTOCOL_VERSION,
            EpochField::PROTOCOL_CONFIG_FEATURE_FLAGS,
            EpochField::PROTOCOL_CONFIG_ATTRIBUTES,
        ])
        .await?
        .into_inner();
    let protocol_config = epoch.protocol_config()?;
    let protocol_version = ProtocolVersion::new(protocol_config.version()?);
    let feature_flags = protocol_config.feature_flags()?;
    let attributes = protocol_config.attributes()?;
    let u64_attribute = |name: &str| {
        attributes
            .get(name)
            .and_then(|value| value.parse::<u64>().ok())
    };
    let u32_attribute = |name: &str| {
        attributes
            .get(name)
            .and_then(|value| value.parse::<u32>().ok())
    };
    let protocol_build_config = ProtocolBuildConfig {
        allow_view_function: feature_flags
            .get("package_metadata_with_dynamic_module_metadata")
            .copied()
            .unwrap_or(false),
        max_move_package_size: u64_attribute("max_move_package_size"),
        max_move_system_package_size: u64_attribute("max_move_system_package_size"),
    };

    Ok(NetworkBuildConfig {
        protocol_version,
        protocol_build_config,
        min_move_binary_format_version: u32_attribute("min_move_binary_format_version"),
        move_binary_format_version: u32_attribute("move_binary_format_version"),
    })
}

async fn compile_package_simple(
    grpc_client: &GrpcClient,
    mut build_config: MoveBuildConfig,
    package_path: &Path,
    chain_id: Option<String>,
    protocol_build_config: &ProtocolBuildConfig,
) -> Result<CompiledPackage, anyhow::Error> {
    build_config.implicit_dependencies = implicit_deps(latest_system_packages());
    let config = BuildConfig {
        config: resolve_lock_file_path(build_config, Some(package_path))?,
        run_bytecode_verifier: false,
        print_diags_to_stderr: false,
        chain_id: chain_id.clone(),
        protocol_build_config: *protocol_build_config,
    };
    let resolution_graph = config.resolution_graph(package_path, chain_id.clone())?;
    let mut compiled_package = build_from_resolution_graph(
        resolution_graph,
        false,
        false,
        chain_id,
        protocol_build_config,
    )?;
    pkg_tree_shake(grpc_client, false, &mut compiled_package).await?;

    Ok(compiled_package)
}

pub(crate) async fn upgrade_package(
    grpc_client: &GrpcClient,
    build_config: MoveBuildConfig,
    package_path: &Path,
    upgrade_capability: ObjectId,
    with_unpublished_dependencies: bool,
    skip_dependency_verification: bool,
    env_alias: Option<String>,
) -> Result<(u8, CompiledPackage), anyhow::Error> {
    let mut compiled_package = compile_package(
        grpc_client,
        build_config,
        package_path,
        with_unpublished_dependencies,
        skip_dependency_verification,
    )
    .await?;

    pkg_tree_shake(
        grpc_client,
        with_unpublished_dependencies,
        &mut compiled_package,
    )
    .await?;

    compiled_package.published_at.as_ref().map_err(|e| match e {
        PublishedAtError::NotPresent => {
            anyhow!("No 'published-at' field in Move.toml or 'published-id' in Move.lock for package to be upgraded.")
        }
        PublishedAtError::Invalid(v) => anyhow!(
            "Invalid 'published-at' field in Move.toml or 'published-id' in Move.lock of package to be upgraded. \
                         Expected an on-chain address, but found: {v:?}"
        ),
        PublishedAtError::Conflict {
            id_lock,
            id_manifest,
        } => {
            let env_alias = format!("(currently {})", env_alias.unwrap_or_default());
            anyhow!(
                "Conflicting published package address: `Move.toml` contains published-at address \
                 {id_manifest} but `Move.lock` file contains published-at address {id_lock}. \
                 You may want to:
 - delete the published-at address in the `Move.toml` if the `Move.lock` address is correct; OR
 - update the `Move.lock` address using the `iota manage-package` command to be the same as the `Move.toml`; OR
 - check that your `iota active-env` {env_alias} corresponds to the chain on which the package is published (i.e., devnet, testnet, mainnet); OR
 - contact the maintainer if this package is a dependency and request resolving the conflict."
            )
        }
    })?;

    let object = grpc_client
        .objects([upgrade_capability])
        .read_mask(ObjectField::BCS)
        .await?
        .into_inner()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Could not find upgrade capability at {upgrade_capability}"))??
        .object()?;

    let upgrade_cap: UpgradeCap = match object.data() {
        ObjectData::Struct(move_struct) => bcs::from_bytes(move_struct.contents())?,
        _ => bail!("Upgrade capability is not a Move Object"),
    };
    // We keep the existing policy -- no fancy policies or changing the upgrade
    // policy at the moment. To change the policy you can call a Move function in
    // the `package` module to change this policy.
    let upgrade_policy = upgrade_cap.policy;

    Ok((upgrade_policy, compiled_package))
}

pub(crate) async fn compile_package(
    grpc_client: &GrpcClient,
    mut build_config: MoveBuildConfig,
    package_path: &Path,
    with_unpublished_dependencies: bool,
    skip_dependency_verification: bool,
) -> Result<CompiledPackage, anyhow::Error> {
    let network_build_config = fetch_network_build_config(grpc_client).await?;
    let protocol_build_config = network_build_config.protocol_build_config;

    build_config.implicit_dependencies =
        implicit_deps_for_protocol_version(network_build_config.protocol_version)?;
    let config = resolve_lock_file_path(build_config, Some(package_path))?;
    let run_bytecode_verifier = true;
    let print_diags_to_stderr = true;
    let chain_id = fetch_chain_id(grpc_client).await.ok();
    let config = BuildConfig {
        config,
        run_bytecode_verifier,
        print_diags_to_stderr,
        chain_id: chain_id.clone(),
        protocol_build_config,
    };
    let resolution_graph = config.resolution_graph(package_path, chain_id.clone())?;
    let (_, dependencies) = gather_published_ids(&resolution_graph, chain_id.clone());

    check_conflicting_addresses(&dependencies.conflicting, false)?;
    check_invalid_dependencies(&dependencies.invalid)?;

    if !with_unpublished_dependencies {
        check_unpublished_dependencies(&dependencies.unpublished)?;
    };
    let mut compiled_package = build_from_resolution_graph(
        resolution_graph,
        run_bytecode_verifier,
        print_diags_to_stderr,
        chain_id,
        &protocol_build_config,
    )?;

    pkg_tree_shake(
        grpc_client,
        with_unpublished_dependencies,
        &mut compiled_package,
    )
    .await?;

    // Check that the package's Move version is compatible with the chain's
    if let Some(min_version) = network_build_config.min_move_binary_format_version {
        for module in compiled_package.get_modules_and_deps() {
            if module.version() < min_version {
                return Err(IotaError::ModulePublishFailure {
                    error: format!(
                        "Module {} has a version {} that is \
                         lower than the minimum version {min_version} supported by the chain.",
                        module.self_id(),
                        module.version(),
                    ),
                }
                .into());
            }
        }
    }

    // Check that the package's Move version is compatible with the chain's
    if let Some(max_version) = network_build_config.move_binary_format_version {
        for module in compiled_package.get_modules_and_deps() {
            if module.version() > max_version {
                let help_msg = if module.version() == 7 {
                    "This is because you used enums in your Move package but tried to publish it to \
                    a chain that does not yet support enums in Move."
                } else {
                    ""
                };
                return Err(IotaError::ModulePublishFailure {
                    error: format!(
                        "Module {} has a version {} that is \
                         higher than the maximum version {max_version} supported by the chain.{help_msg}",
                        module.self_id(),
                        module.version(),
                    ),
                }
                .into());
            }
        }
    }

    if !compiled_package.is_system_package() {
        if let Some(already_published) = compiled_package.published_root_module() {
            return Err(IotaError::ModulePublishFailure {
                error: format!(
                    "Modules must all have 0x0 as their addresses. \
                     Violated by module {:?}",
                    already_published.self_id(),
                ),
            }
            .into());
        }
    }
    if with_unpublished_dependencies {
        compiled_package.verify_unpublished_dependencies(&dependencies.unpublished)?;
    }
    if !skip_dependency_verification {
        let verifier = BytecodeSourceVerifier::new(grpc_client);
        if let Err(e) = verifier
            .verify(&compiled_package, ValidationMode::deps())
            .await
        {
            return Err(IotaError::ModulePublishFailure {
                error: format!(
                    "[warning] {e}\n\
                     \n\
                     This may indicate that the on-chain version(s) of your package's dependencies \
                     may behave differently than the source version(s) your package was built \
                     against.\n\
                     \n\
                     Fix this by rebuilding your packages with source versions matching on-chain \
                     versions of dependencies, or ignore this warning by re-running with the \
                     --skip-dependency-verification flag."
                ),
            }
            .into());
        } else {
            eprintln!(
                "{}",
                "Successfully verified dependencies on-chain against source."
                    .bold()
                    .green(),
            );
        }
    } else {
        eprintln!("{}", "Skipping dependency verification".bold().yellow());
    }

    if compiled_package
        .get_package_bytes(with_unpublished_dependencies)
        .is_empty()
    {
        return Err(IotaError::ModulePublishFailure {
            error: "No modules found in the package".to_string(),
        }
        .into());
    }

    compiled_package
        .package
        .compiled_package_info
        .build_flags
        .update_lock_file_toolchain_version(package_path, env!("CARGO_PKG_VERSION").into())
        .map_err(|e| IotaError::ModuleBuildFailure {
            error: format!("Failed to update Move.lock toolchain version: {e}"),
        })?;

    Ok(compiled_package)
}

/// Return the correct implicit dependencies for the [version], producing a
/// warning or error if the protocol version is unknown or old
pub(crate) fn implicit_deps_for_protocol_version(
    version: ProtocolVersion,
) -> anyhow::Result<Dependencies> {
    if version > ProtocolVersion::MAX + 2 {
        eprintln!(
            "[{}]: The network is using protocol version {}, but this binary only recognizes protocol version {}; \
            the system packages used for compilation (e.g. MoveStdlib) may be out of date. If you have errors related to \
            system packages, you may need to update your CLI.",
            "warning".bold().yellow(),
            version.as_u64(),
            ProtocolVersion::MAX.as_u64()
        )
    }

    Ok(implicit_deps(system_packages_for_protocol(version)?.0))
}

impl Display for IotaClientCommandResult {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut writer = String::new();
        match self {
            IotaClientCommandResult::AddAccount(new_account) => {
                let mut builder = TableBuilder::default();
                builder.push_record(vec!["address", new_account.address.to_string().as_str()]);
                builder.push_record(vec!["alias", new_account.alias.as_str()]);

                let mut table = builder.build();
                table.with(TableStyle::rounded());
                table.with(TablePanel::header("Added account to the keystore."));

                table.with(
                    TableModify::new(TableCell::new(0, 0))
                        .with(TableBorder::default().corner_bottom_right('┬')),
                );
                table.with(
                    TableModify::new(TableCell::new(0, 0))
                        .with(TableBorder::default().corner_top_right('─')),
                );

                write!(f, "{table}")?
            }
            IotaClientCommandResult::Addresses(addresses) => {
                let mut builder = TableBuilder::default();
                builder.set_header(vec!["alias", "address", "source", "active"]);
                for (alias, address, source) in &addresses.addresses {
                    let active_address = if address == &addresses.active_address {
                        "*".to_string()
                    } else {
                        "".to_string()
                    };
                    builder.push_record([
                        alias.to_string(),
                        address.to_string(),
                        source.to_string(),
                        active_address,
                    ]);
                }
                let mut table = builder.build();
                let style = TableStyle::rounded();
                table.with(style);
                write!(f, "{table}")?
            }
            IotaClientCommandResult::Balance(coins, with_coins) => {
                if coins.is_empty() {
                    return write!(f, "No coins found for this address.");
                }
                let mut builder = TableBuilder::default();
                pretty_print_balance(coins, &mut builder, *with_coins);
                let mut table = builder.build();
                table.with(TablePanel::header("Balance of coins owned by this address"));
                table.with(TableStyle::rounded().horizontals([HorizontalLine::new(
                    1,
                    TableStyle::modern().get_horizontal(),
                )]));
                table.with(tabled::settings::style::BorderSpanCorrection);
                write!(f, "{table}")?;
            }
            IotaClientCommandResult::DynamicFieldQuery(df_refs) => {
                let json_obj = json!(df_refs);
                let mut table = json_to_table(&json_obj);
                let style = TableStyle::rounded().horizontals([]);
                table.with(style);
                write!(f, "{table}")?
            }
            IotaClientCommandResult::Gas(gas_coins) => {
                let gas_coins = gas_coins
                    .iter()
                    .map(GasCoinOutput::from)
                    .collect::<Vec<_>>();
                if gas_coins.is_empty() {
                    write!(f, "No gas coins are owned by this address")?;
                    return Ok(());
                }

                let mut builder = TableBuilder::default();
                builder.set_header(vec![
                    "gasCoinId",
                    "nanosBalance (NANOS)",
                    "iotaBalance (IOTA)",
                ]);
                for coin in &gas_coins {
                    builder.push_record(vec![
                        coin.gas_coin_id.to_string(),
                        coin.nanos_balance.to_string(),
                        coin.iota_balance.to_string(),
                    ]);
                }
                let mut table = builder.build();
                table.with(TableStyle::rounded());
                if gas_coins.len() > 10 {
                    table.with(TablePanel::header(format!(
                        "Showing {} gas coins and their balances.",
                        gas_coins.len()
                    )));
                    table.with(TablePanel::footer(format!(
                        "Showing {} gas coins and their balances.",
                        gas_coins.len()
                    )));
                    table.with(TableStyle::rounded().horizontals([
                        HorizontalLine::new(1, TableStyle::modern().get_horizontal()),
                        HorizontalLine::new(2, TableStyle::modern().get_horizontal()),
                        HorizontalLine::new(
                            gas_coins.len() + 2,
                            TableStyle::modern().get_horizontal(),
                        ),
                    ]));
                    table.with(tabled::settings::style::BorderSpanCorrection);
                }
                write!(f, "{table}")?;
            }
            IotaClientCommandResult::NewAddress(new_address) => {
                let mut builder = TableBuilder::default();
                builder.push_record(vec!["alias", new_address.alias.as_str()]);
                builder.push_record(vec!["address", new_address.address.to_string().as_str()]);
                builder.push_record(vec![
                    "publicBase64Key",
                    new_address.public_base64_key.as_str(),
                ]);
                builder.push_record(vec![
                    "publicBase64KeyWithFlag",
                    new_address.public_base64_key_with_flag.as_str(),
                ]);
                let key_scheme = lowercase_key_scheme(new_address.key_scheme);
                builder.push_record(vec!["keyScheme", key_scheme.as_str()]);
                builder.push_record(vec![
                    "recoveryPhrase",
                    new_address.recovery_phrase.to_string().as_str(),
                ]);

                let mut table = builder.build();
                table.with(TableStyle::rounded());
                table.with(TablePanel::header(
                    "Created new keypair and saved it to keystore.",
                ));

                table.with(
                    TableModify::new(TableCell::new(0, 0))
                        .with(TableBorder::default().corner_bottom_right('┬')),
                );
                table.with(
                    TableModify::new(TableCell::new(0, 0))
                        .with(TableBorder::default().corner_top_right('─')),
                );

                write!(f, "{table}")?
            }
            IotaClientCommandResult::Object(object, content, _display) => {
                let mut object = ObjectOutput::from(object);
                object.content = content.clone();
                let json_obj = json!(&object);
                let mut table = json_to_table(&json_obj);
                table.with(TableStyle::rounded().horizontals([]));
                writeln!(f, "{table}")?
            }
            IotaClientCommandResult::Objects(object_refs) => {
                if object_refs.is_empty() {
                    writeln!(f, "This address has no owned objects.")?
                } else {
                    let objects = object_refs
                        .iter()
                        .map(|entry| ObjectsOutput::from(&entry.object))
                        .collect::<Vec<_>>();
                    let json_obj = json!(objects);
                    let mut table = json_to_table(&json_obj);
                    table.with(TableStyle::rounded().horizontals([]));
                    writeln!(f, "{table}")?
                }
            }
            IotaClientCommandResult::ExecutedTransaction(out) => {
                write!(
                    writer,
                    "{}",
                    crate::displays::ExecutedTransactionDisplay {
                        executed: &out.executed,
                        sections: &out.sections,
                    }
                )?;
            }
            IotaClientCommandResult::RawObject(object) => {
                let raw_object = match object.data() {
                    ObjectData::Struct(move_struct) => {
                        let bytes = move_struct.contents();
                        format!("{:?}\nNumber of bytes: {}", bytes, bytes.len())
                    }
                    ObjectData::Package(package) => {
                        let mut temp = String::new();
                        let mut bcs_bytes = 0usize;
                        for m in &package.modules {
                            temp.push_str(&format!("{m:?}\n"));
                            bcs_bytes += m.1.len()
                        }
                        format!("{temp}Number of bytes: {bcs_bytes}")
                    }
                    _ => "Unsupported object data".to_string().red().to_string(),
                };
                writeln!(writer, "{raw_object}")?;
            }
            IotaClientCommandResult::RemoveAddress(address) => {
                write!(writer, "Removed address \"{address}\" from keystore.")?
            }
            IotaClientCommandResult::ComputeTransactionDigest(tx_data) => {
                writeln!(writer, "{}", tx_data.digest())?;
            }
            IotaClientCommandResult::SerializedUnsignedTransaction(tx_data) => {
                writeln!(writer, "{}", tx_data.to_base64())?;
            }
            IotaClientCommandResult::SerializedSignedTransaction(sender_signed_tx) => {
                writeln!(writer, "{}", sender_signed_tx.to_base64())?;
            }
            IotaClientCommandResult::SyncClientState => {
                writeln!(writer, "Client state sync complete.")?;
            }
            IotaClientCommandResult::ChainIdentifier(ci) => {
                writeln!(writer, "{ci}")?;
            }
            IotaClientCommandResult::Switch(response) => {
                write!(writer, "{response}")?;
            }
            IotaClientCommandResult::ActiveAddress(response) => {
                match response {
                    Some(r) => write!(writer, "{r}")?,
                    None => write!(writer, "None")?,
                };
            }
            IotaClientCommandResult::ActiveEnv(env) => {
                write!(writer, "{}", env.as_deref().unwrap_or("None"))?;
            }
            IotaClientCommandResult::NewEnv(env) => {
                writeln!(writer, "Added new IOTA env [{}] to config.", env.alias())?;
            }
            IotaClientCommandResult::Envs(envs, active) => {
                let mut builder = TableBuilder::default();
                builder.set_header(["alias", "url", "active"]);
                for env in envs {
                    builder.push_record(vec![env.alias().clone(), env.rpc().clone(), {
                        if Some(env.alias().as_str()) == active.as_deref() {
                            "*".to_string()
                        } else {
                            "".to_string()
                        }
                    }]);
                }
                let mut table = builder.build();
                table.with(TableStyle::rounded());
                write!(f, "{table}")?
            }
            IotaClientCommandResult::VerifySource => {
                writeln!(writer, "Source verification succeeded!")?;
            }
            IotaClientCommandResult::VerifyBytecodeMeter {
                success,
                max_package_ticks,
                max_module_ticks,
                max_function_ticks,
                used_ticks,
            } => {
                let mut builder = TableBuilder::default();

                /// Convert ticks to string, using commas as thousands
                /// separators
                fn format_ticks(ticks: u128) -> String {
                    let ticks = ticks.to_string();
                    let mut formatted = String::with_capacity(ticks.len() + ticks.len() / 3);
                    for (i, c) in ticks.chars().rev().enumerate() {
                        if i != 0 && (i % 3 == 0) {
                            formatted.push(',');
                        }
                        formatted.push(c);
                    }
                    formatted.chars().rev().collect()
                }

                // Build up the limits table
                builder.push_record(vec!["Limits"]);
                builder.push_record(vec![
                    "packages".to_string(),
                    max_package_ticks.map_or_else(|| "None".to_string(), format_ticks),
                ]);
                builder.push_record(vec![
                    "  modules".to_string(),
                    max_module_ticks.map_or_else(|| "None".to_string(), format_ticks),
                ]);
                builder.push_record(vec![
                    "    functions".to_string(),
                    max_function_ticks.map_or_else(|| "None".to_string(), format_ticks),
                ]);

                // Build up usage table
                builder.push_record(vec!["Ticks Used"]);
                let mut stack = vec![used_ticks];
                while let Some(usage) = stack.pop() {
                    let indent = match usage.scope {
                        Scope::Transaction => 0,
                        Scope::Package => 0,
                        Scope::Module => 2,
                        Scope::Function => 4,
                    };

                    builder.push_record(vec![
                        format!("{:indent$}{}", "", usage.name),
                        format_ticks(usage.ticks),
                    ]);

                    stack.extend(usage.children.iter().rev())
                }

                let mut table = builder.build();

                let message = if *success {
                    "Package will pass metering check!"
                } else {
                    "Package will NOT pass metering check!"
                };

                // Add overall header and footer message;
                table.with(TablePanel::header(message));
                table.with(TablePanel::footer(message));

                // Set-up spans for headers
                table.with(TableModify::new(TableRows::new(0..2)).with(TableSpan::column(2)));
                table.with(TableModify::new(TableRows::single(5)).with(TableSpan::column(2)));

                // Styling
                table.with(TableStyle::rounded());
                table.with(TableModify::new(TableCols::new(1..)).with(TableAlignment::right()));

                // Separators before and after headers/footers
                let hl = TableStyle::modern().get_horizontal();
                let last = table.count_rows() - 1;
                table.with(HorizontalLine::new(2, hl));
                table.with(HorizontalLine::new(5, hl));
                table.with(HorizontalLine::new(6, hl));
                table.with(HorizontalLine::new(last, hl));

                table.with(tabled::settings::style::BorderSpanCorrection);

                writeln!(f, "{table}")?;
            }
            IotaClientCommandResult::Sign(sign_data) => {
                let mut builder = TableBuilder::default();
                builder.push_record(vec![
                    "iota_address",
                    sign_data.iota_address.to_string().as_str(),
                ]);
                builder.push_record(vec!["raw_tx_data", sign_data.raw_tx_data.as_str()]);
                builder.push_record(vec!["intent", &format!("{:?}", sign_data.intent)]);
                builder.push_record(vec!["raw_intent_msg", sign_data.raw_intent_msg.as_str()]);
                builder.push_record(vec!["digest", sign_data.digest.as_str()]);
                builder.push_record(vec!["iota_signature", sign_data.iota_signature.as_str()]);

                let mut table = builder.build();
                table.with(TableStyle::rounded());
                table.with(TablePanel::header("Signed transaction data."));

                table.with(
                    TableModify::new(TableCell::new(0, 0))
                        .with(TableBorder::default().corner_bottom_right('┬')),
                );

                writeln!(f, "{table}")?;
            }
            IotaClientCommandResult::NoOutput => {}
            IotaClientCommandResult::DryRun(result) => {
                writeln!(
                    f,
                    "{}",
                    crate::displays::DryRunDisplay {
                        simulated: &result.simulated,
                        transaction: &result.transaction,
                    }
                )?;
            }
            IotaClientCommandResult::DevInspect(simulated) => {
                writeln!(f, "{}", Pretty(&**simulated))?;
            }
            IotaClientCommandResult::DryRunLocal(output) => {
                writeln!(f, "{}", Pretty(output.as_ref()))?;
            }
            IotaClientCommandResult::DevInspectLocal(output) => {
                writeln!(f, "{}", Pretty(output.as_ref()))?;
            }
        }
        write!(f, "{}", writer.trim_end_matches('\n'))
    }
}

fn convert_number_to_string(value: Value) -> Value {
    match value {
        Value::Number(n) => Value::String(n.to_string()),
        Value::Array(a) => Value::Array(a.into_iter().map(convert_number_to_string).collect()),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, v)| (k, convert_number_to_string(v)))
                .collect(),
        ),
        _ => value,
    }
}

impl Debug for IotaClientCommandResult {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let s = crate::unwrap_err_to_string(|| match self {
            IotaClientCommandResult::Gas(gas_coins) => {
                let gas_coins = gas_coins
                    .iter()
                    .map(GasCoinOutput::from)
                    .collect::<Vec<_>>();
                Ok(serde_json::to_string_pretty(&gas_coins)?)
            }
            IotaClientCommandResult::ExecutedTransaction(out) => {
                // Convert here (not via the `Serialize` impl) so a conversion
                // failure surfaces as an error rather than a success-looking
                // `{"error": ...}` JSON object.
                let response = crate::executed_transaction_response::executed_transaction_to_response(
                    &out.executed,
                )?;
                let response = crate::executed_transaction_response::narrow_response(
                    response,
                    &out.sections,
                );
                Ok(serde_json::to_string_pretty(&response)?)
            }
            IotaClientCommandResult::Object(object, content, display) => {
                let data = crate::object_response::object_data_for_json(object, content, display);
                Ok(serde_json::to_string_pretty(&data)?)
            }
            IotaClientCommandResult::Objects(objects) => {
                let responses = objects
                    .iter()
                    .map(|entry| {
                        crate::object_response::object_response_for_json(
                            &entry.object,
                            &entry.content,
                            &entry.display,
                        )
                    })
                    .collect::<Vec<_>>();
                Ok(serde_json::to_string_pretty(&responses)?)
            }
            IotaClientCommandResult::RawObject(object) => {
                let data = crate::object_response::raw_object_data_for_json(object);
                Ok(serde_json::to_string_pretty(&data)?)
            }
            _ => Ok(serde_json::to_string_pretty(self)?),
        });
        write!(f, "{s}")
    }
}

impl IotaClientCommandResult {
    pub fn objects_response(&self) -> Option<Vec<iota_sdk_types::Object>> {
        use IotaClientCommandResult::*;
        match self {
            Object(o, _, _) | RawObject(o) => Some(vec![o.clone()]),
            Objects(entries) => Some(entries.iter().map(|e| e.object.clone()).collect()),
            _ => None,
        }
    }
}

impl PrintableResult for IotaClientCommandResult {}

/// Serialize the parts of a gRPC simulation result that the CLI surfaces as
/// JSON: the simulated transaction's digest, effects, events, object changes
/// and balance changes (dry-run) and command results (dev-inspect). Fields the
/// read mask omitted are serialized as `null`.
fn serialize_simulated_transaction<S>(
    simulated: &SimulatedTransaction,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeStruct;

    let executed = simulated.executed_transaction().ok();
    let digest = executed.and_then(|e| e.transaction().and_then(|t| t.digest()).ok());
    let effects = executed.and_then(|e| e.effects().and_then(|e| e.effects()).ok());
    let events = executed.and_then(|e| e.events().and_then(|e| e.events()).ok());
    let object_changes = executed
        .and_then(|e| e.object_changes().ok())
        .map(|changes| {
            changes
                .object_changes
                .iter()
                .filter_map(|c| {
                    crate::executed_transaction_response::proto_object_change_to_json_rpc(c).ok()
                })
                .collect::<Vec<_>>()
        });
    let balance_changes = executed
        .and_then(|e| e.balance_changes().ok())
        .map(|changes| {
            changes
                .balance_changes
                .iter()
                .filter_map(|c| {
                    crate::executed_transaction_response::proto_balance_change_to_json_rpc(c).ok()
                })
                .collect::<Vec<_>>()
        });
    let command_output_json = |output: &iota_grpc_types::v1::command::CommandOutput| {
        serde_json::json!({
            "type": output.type_tag().ok().map(|t| t.to_string()),
            "bcs": output.output_bcs().ok().map(Base64::encode),
        })
    };
    let command_results = simulated.command_results().map(|results| {
        results
            .results
            .iter()
            .map(|result| {
                let mutable_reference_outputs = result
                    .mutated_by_ref()
                    .map(|m| {
                        m.outputs
                            .iter()
                            .map(command_output_json)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let return_values = result
                    .return_values()
                    .map(|r| {
                        r.outputs
                            .iter()
                            .map(command_output_json)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                serde_json::json!({
                    "mutableReferenceOutputs": mutable_reference_outputs,
                    "returnValues": return_values,
                })
            })
            .collect::<Vec<_>>()
    });

    let mut state = serializer.serialize_struct("SimulatedTransaction", 6)?;
    state.serialize_field("digest", &digest)?;
    state.serialize_field("effects", &effects)?;
    state.serialize_field("events", &events)?;
    state.serialize_field("objectChanges", &object_changes)?;
    state.serialize_field("balanceChanges", &balance_changes)?;
    state.serialize_field("commandResults", &command_results)?;
    state.end()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddressesOutput {
    pub active_address: Address,
    pub addresses: Vec<(String, Address, String)>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicFieldOutput {
    pub has_next_page: bool,
    pub next_cursor: Option<ObjectId>,
    pub data: Vec<DynamicFieldEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicFieldEntry {
    pub name: DynamicFieldNameOutput,
    pub bcs_name: String,
    #[serde(rename = "type")]
    pub type_: DynamicFieldType,
    pub object_type: String,
    pub object_id: ObjectId,
    pub version: Version,
    pub digest: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicFieldNameOutput {
    /// Move type of the dynamic field's name.
    #[serde(rename = "type")]
    pub type_: String,
    /// The name value, rendered as JSON by the node. Left out when the node did
    /// not return it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
}

/// Build a [`DynamicFieldEntry`] from the gRPC `DynamicField`.
///
/// The name's Move type, its BCS bytes, and the node's JSON rendering of the
/// name value (`json_name`) are surfaced.
fn dynamic_field_entry(
    df: &iota_grpc_types::v1::dynamic_field::DynamicField,
) -> anyhow::Result<DynamicFieldEntry> {
    use iota_grpc_types::v1::dynamic_field::dynamic_field::DynamicFieldKind;

    let kind = df
        .kind
        .and_then(|kind| DynamicFieldKind::try_from(kind).ok())
        .unwrap_or(DynamicFieldKind::Unknown);

    let bcs_name = df
        .name
        .as_ref()
        .map(|name| Base64::encode(name.as_bytes()))
        .unwrap_or_default();

    // The value type is the Move type stored in a plain dynamic field, or the
    // child object's type for a dynamic object field.
    let object_type = df
        .value_type
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    // The owning `0x2::dynamic_field::Field<Name, Value>` object carries the
    // name type as its first type parameter.
    let field_object = df
        .field_object
        .as_ref()
        .map(|object| object.object())
        .transpose()?;
    let name_type = field_object
        .as_ref()
        .and_then(dynamic_field_name_type)
        .unwrap_or_else(|| "unknown".to_string());

    let (type_, object_id, version, digest) = match kind {
        DynamicFieldKind::Object => {
            let child = df
                .child_object
                .as_ref()
                .map(|object| object.object())
                .transpose()?
                .ok_or_else(|| anyhow!("dynamic object field is missing its child object"))?;
            let object_ref = child.object_ref();
            (
                DynamicFieldType::DynamicObject,
                *object_ref.object_id(),
                object_ref.version(),
                object_ref.digest().to_string(),
            )
        }
        _ => {
            let object = field_object
                .as_ref()
                .ok_or_else(|| anyhow!("dynamic field is missing its field object"))?;
            let object_ref = object.object_ref();
            (
                DynamicFieldType::DynamicField,
                *object_ref.object_id(),
                object_ref.version(),
                object_ref.digest().to_string(),
            )
        }
    };

    Ok(DynamicFieldEntry {
        name: DynamicFieldNameOutput {
            type_: name_type,
            value: df.json_name().ok(),
        },
        bcs_name,
        type_,
        object_type,
        object_id,
        version,
        digest,
    })
}

/// Extract the Move type of a dynamic field's name from its
/// `0x2::dynamic_field::Field<Name, Value>` object, unwrapping the
/// `dynamic_object_field::Wrapper<Name>` for dynamic object fields.
fn dynamic_field_name_type(object: &iota_sdk_types::Object) -> Option<String> {
    let field_type = object.struct_tag()?;
    let name_type = field_type.type_params().first()?;
    if let Some(inner) = name_type.as_opt_struct_tag() {
        if inner.module().as_str() == "dynamic_object_field" && inner.name().as_str() == "Wrapper" {
            if let Some(wrapped) = inner.type_params().first() {
                return Some(wrapped.to_string());
            }
        }
    }
    Some(name_type.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddAccountOutput {
    pub address: Address,
    pub alias: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAddressOutput {
    pub alias: String,
    pub address: Address,
    pub public_base64_key: String,
    pub public_base64_key_with_flag: String,
    #[serde(serialize_with = "serialize_key_scheme")]
    pub key_scheme: SignatureScheme,
    pub recovery_phrase: String,
}

fn serialize_key_scheme<S: serde::Serializer>(
    value: &SignatureScheme,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&lowercase_key_scheme(*value))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectOutput {
    pub object_id: ObjectId,
    pub version: Version,
    pub digest: String,
    #[serde(rename = "type")]
    pub obj_type: String,
    pub owner: Owner,
    #[serde(rename = "previousTransaction")]
    pub prev_tx: TransactionDigest,
    pub storage_rebate: u64,
    /// The object's Move contents, rendered as JSON by the node. Populated for
    /// the `object` command; left out when the node did not return it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
}

impl From<&iota_sdk_types::Object> for ObjectOutput {
    fn from(obj: &iota_sdk_types::Object) -> Self {
        let obj_type = match obj.object_type() {
            ObjectType::Struct(tag) => tag.to_string(),
            ObjectType::Package => "Package".to_string(),
            _ => "unknown".to_string(),
        };
        let object_ref = obj.object_ref();
        Self {
            object_id: *object_ref.object_id(),
            version: object_ref.version(),
            digest: object_ref.digest().to_string(),
            obj_type,
            owner: *obj.owner(),
            prev_tx: obj.previous_transaction(),
            storage_rebate: obj.storage_rebate(),
            content: None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GasCoinOutput {
    pub gas_coin_id: ObjectId,
    pub nanos_balance: u64,
    pub iota_balance: String,
}

impl From<&GasCoin> for GasCoinOutput {
    fn from(gas_coin: &GasCoin) -> Self {
        Self {
            gas_coin_id: *gas_coin.id(),
            nanos_balance: gas_coin.value(),
            iota_balance: format_balance(gas_coin.value() as u128, 9, 2, None),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectsOutput {
    pub object_id: ObjectId,
    pub version: Version,
    pub digest: String,
    pub object_type: String,
}

impl ObjectsOutput {
    fn from(obj: &iota_sdk_types::Object) -> Self {
        // this replicates the object type display as in the iota explorer
        let object_type = match obj.object_type() {
            ObjectType::Struct(x) => {
                let address = x.address().to_raw_hex();
                // check if the address has length of 64 characters
                // otherwise, keep it as it is
                let address = if address.len() == 64 {
                    format!("0x{}..{}", &address[..4], &address[address.len() - 4..])
                } else {
                    address
                };
                format!("{}::{}::{}", address, x.module(), x.name(),)
            }
            ObjectType::Package => "Package".to_string(),
            _ => "unknown".to_string(),
        };
        let object_ref = obj.object_ref();
        Self {
            object_id: *object_ref.object_id(),
            version: object_ref.version(),
            digest: Base64::encode(object_ref.digest().bytes()),
            object_type,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoinTypeBalance {
    pub coin_type: String,
    pub name: String,
    pub symbol: String,
    pub decimals: u8,
    pub description: String,
    pub icon_url: Option<String>,
    pub id: Option<ObjectId>,
    pub coins: Vec<CoinBalance>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoinBalance {
    pub coin_object_id: ObjectId,
    #[serde(serialize_with = "serialize_u64_as_string")]
    pub balance: u64,
}

/// Serialize an integer as a decimal string, matching the JSON-RPC output that
/// encoded large integers as strings to avoid JavaScript precision loss.
fn serialize_u64_as_string<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.collect_str(value)
}

/// A successfully executed transaction plus the `--display` sections the user
/// asked to render. Only the executed transaction is serialized for `--json`
/// (as the historical `IotaTransactionBlockResponse` shape); the sections drive
/// the human-readable `Display` and are not part of the JSON output.
pub struct ExecutedTransactionOutput {
    pub executed: Box<iota_grpc_types::v1::transaction::ExecutedTransaction>,
    pub sections: HashSet<DisplayOption>,
}

impl Serialize for ExecutedTransactionOutput {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        crate::executed_transaction_response::serialize_executed_transaction_narrowed(
            &self.executed,
            &self.sections,
            serializer,
        )
    }
}

/// A dry-run result plus the transaction it simulated. Only the simulated
/// transaction is serialized for `--json`; the transaction drives the
/// human-readable `Display`.
pub struct DryRunResult {
    pub simulated: Box<SimulatedTransaction>,
    pub transaction: Transaction,
}

impl Serialize for DryRunResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serialize_simulated_transaction(&self.simulated, serializer)
    }
}

/// An owned object together with the server-rendered `content` and `display`
/// that `objects --json` surfaces for it.
///
/// `Serialize` is only required to satisfy the untagged `IotaClientCommandResult`
/// derive; the `objects --json` output is produced by the `Debug` impl, which
/// builds `IotaObjectResponse`s from these fields.
#[derive(Serialize)]
pub struct OwnedObject {
    pub object: iota_sdk_types::Object,
    pub content: Option<serde_json::Value>,
    pub display: Option<iota_json_rpc_types::DisplayFieldsResponse>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum IotaClientCommandResult {
    ActiveAddress(Option<Address>),
    ActiveEnv(Option<String>),
    AddAccount(AddAccountOutput),
    Addresses(AddressesOutput),
    Balance(Vec<CoinTypeBalance>, bool),
    ChainIdentifier(String),
    ComputeTransactionDigest(Transaction),
    DynamicFieldQuery(DynamicFieldOutput),
    DryRun(DryRunResult),
    DevInspect(
        #[serde(serialize_with = "serialize_simulated_transaction")] Box<SimulatedTransaction>,
    ),
    DryRunLocal(Box<DryRunOutput>),
    DevInspectLocal(Box<DevInspectOutput>),
    Envs(Vec<IotaEnv>, Option<String>),
    ExecutedTransaction(ExecutedTransactionOutput),
    Gas(Vec<GasCoin>),
    NewAddress(NewAddressOutput),
    NewEnv(IotaEnv),
    NoOutput,
    Object(
        iota_sdk_types::Object,
        Option<serde_json::Value>,
        Option<iota_json_rpc_types::DisplayFieldsResponse>,
    ),
    Objects(Vec<OwnedObject>),
    RawObject(iota_sdk_types::Object),
    RemoveAddress(Address),
    SerializedSignedTransaction(SenderSignedTransaction),
    SerializedUnsignedTransaction(Transaction),
    Sign(SignData),
    Switch(SwitchResponse),
    SyncClientState,
    VerifyBytecodeMeter {
        success: bool,
        max_package_ticks: Option<u128>,
        max_module_ticks: Option<u128>,
        max_function_ticks: Option<u128>,
        used_ticks: Accumulator,
    },
    VerifySource,
}

#[derive(Serialize, Clone)]
pub struct SwitchResponse {
    /// Active address
    pub address: Option<String>,
    pub env: Option<String>,
}

impl Display for SwitchResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut writer = String::new();

        if let Some(addr) = &self.address {
            writeln!(writer, "Active address switched to {addr}")?;
        }
        if let Some(env) = &self.env {
            writeln!(writer, "Active environment switched to [{env}]")?;
        }
        write!(f, "{writer}")
    }
}

/// Request tokens from the Faucet for the given address
pub async fn request_tokens_from_faucet(
    address: Address,
    url: String,
) -> Result<(), anyhow::Error> {
    let address_str = address.to_string();
    let json_body = json![{
        "FixedAmountRequest": {
            "recipient": &address_str
        }
    }];

    // make the request to the faucet JSON RPC API for coin
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::USER_AGENT, USER_AGENT)
        .json(&json_body)
        .send()
        .await?;

    match resp.status() {
        StatusCode::ACCEPTED | StatusCode::CREATED | StatusCode::OK => {
            let faucet_resp: FaucetResponse = resp.json().await?;

            if let Some(err) = faucet_resp.error {
                bail!("Faucet request was unsuccessful: {err}")
            } else {
                println!(
                    "Request successful. It can take up to 1 minute to get the coin. Run iota client gas to check your gas coins."
                );
            }
        }
        StatusCode::TOO_MANY_REQUESTS => {
            bail!(
                "Faucet service received too many requests from this IP address. Please try again after 60 minutes."
            );
        }
        StatusCode::SERVICE_UNAVAILABLE => {
            bail!("Faucet service is currently overloaded or unavailable. Please try again later.");
        }
        status_code => {
            bail!("Faucet request was unsuccessful: {status_code}");
        }
    }
    Ok(())
}

fn pretty_print_balance(
    balances: &[CoinTypeBalance],
    builder: &mut TableBuilder,
    with_coins: bool,
) {
    let format_decimals = 2;
    let mut table_builder = TableBuilder::default();
    if !with_coins {
        table_builder.set_header(vec!["coin", "balance (raw)", "balance", ""]);
    }
    for balance_by_type in balances {
        let name = balance_by_type.name.as_str();
        let symbol = balance_by_type.symbol.as_str();
        let coin_decimals = balance_by_type.decimals;
        let coins = &balance_by_type.coins;

        let balance = coins.iter().map(|x| x.balance as u128).sum::<u128>();
        let mut inner_table = TableBuilder::default();
        inner_table.set_header(vec!["coinId", "balance (raw)", "balance", ""]);

        if with_coins {
            let coin_numbers = if coins.len() != 1 { "coins" } else { "coin" };
            let balance_formatted = format!(
                "({} {})",
                format_balance(balance, coin_decimals, format_decimals, Some(symbol)),
                symbol
            );
            let summary = format!(
                "{}: {} {coin_numbers}, Balance: {} {}",
                name,
                coins.len(),
                balance,
                balance_formatted
            );
            for c in coins {
                inner_table.push_record(vec![
                    c.coin_object_id.to_string().as_str(),
                    c.balance.to_string().as_str(),
                    format_balance(
                        c.balance as u128,
                        coin_decimals,
                        format_decimals,
                        Some(symbol),
                    )
                    .as_str(),
                ]);
            }
            let mut table = inner_table.build();
            table.with(TablePanel::header(summary));
            table.with(
                TableStyle::rounded()
                    .horizontals([
                        HorizontalLine::new(1, TableStyle::modern().get_horizontal()),
                        HorizontalLine::new(2, TableStyle::modern().get_horizontal()),
                    ])
                    .remove_vertical(),
            );
            table.with(tabled::settings::style::BorderSpanCorrection);
            builder.push_record(vec![table.to_string()]);
        } else {
            table_builder.push_record(vec![
                name,
                balance.to_string().as_str(),
                format_balance(balance, coin_decimals, format_decimals, Some(symbol)).as_str(),
            ]);
        }
    }

    let mut table = table_builder.build();
    table.with(
        TableStyle::rounded()
            .horizontals([HorizontalLine::new(
                1,
                TableStyle::modern().get_horizontal(),
            )])
            .remove_vertical(),
    );
    table.with(tabled::settings::style::BorderSpanCorrection);
    builder.push_record(vec![table.to_string()]);
}

fn divide(value: u128, divisor: u128) -> (u128, u128) {
    let integer_part = value / divisor;
    let fractional_part = value % divisor;
    (integer_part, fractional_part)
}

fn format_balance(
    value: u128,
    coin_decimals: u8,
    format_decimals: usize,
    symbol: Option<&str>,
) -> String {
    let mut suffix = if let Some(symbol) = symbol {
        format!(" {symbol}")
    } else {
        "".to_string()
    };

    let mut coin_decimals = coin_decimals as u32;
    // 10^(coin_decimals + 9) must fit in u128 (10^38 < u128::MAX < 10^39). A coin
    // whose metadata declares an abnormally large `decimals` (attacker-settable)
    // would otherwise overflow the `pow` below; skip the magnitude scaling and
    // print the raw balance for such coins.
    if coin_decimals + 9 > 38 {
        return format!("{value}{suffix}");
    }
    let billions = 10u128.pow(coin_decimals + 9);
    let millions = 10u128.pow(coin_decimals + 6);
    let thousands = 10u128.pow(coin_decimals + 3);
    let units = 10u128.pow(coin_decimals);

    let (whole, fractional) = if value > billions {
        coin_decimals += 9;
        suffix = format!("B{suffix}");
        divide(value, billions)
    } else if value > millions {
        coin_decimals += 6;
        suffix = format!("M{suffix}");
        divide(value, millions)
    } else if value > thousands {
        coin_decimals += 3;
        suffix = format!("K{suffix}");
        divide(value, thousands)
    } else {
        divide(value, units)
    };

    let mut fractional = format!("{fractional:0width$}", width = coin_decimals as usize);
    fractional.truncate(format_decimals);

    format!("{whole}.{fractional}{suffix}")
}

/// Build the transaction for a dry run and simulate it over gRPC with the
/// node's usual Move VM checks (`skip_checks` disabled). When no gas budget is
/// given, it defaults to the maximum allowed by the protocol, capped at the
/// total balance of any explicitly provided gas coins.
async fn simulate_dry_run(
    context: &mut WalletContext,
    signer: Address,
    kind: TransactionKind,
    gas_budget: Option<u64>,
    gas_price: u64,
    gas_payment: Vec<ObjectReference>,
    sponsor: Option<Address>,
) -> Result<(Transaction, SimulatedTransaction), anyhow::Error> {
    let client = context.get_grpc_client().await?;
    // An unset gas budget is sent as zero; the node fills it in during
    // simulation. Computing it client-side from the gas coins' balances would
    // add a protocol-config call and one object fetch per gas coin, and reprint
    // the gas-balance warning on ordinary execution.
    let gas_budget = gas_budget.unwrap_or(0);
    debug!("Gas budget for dry run: {gas_budget}");
    let tx = Transaction::new_with_gas_coins_allow_sponsor(
        kind,
        signer,
        gas_payment,
        gas_budget,
        gas_price,
        sponsor.unwrap_or(signer),
    );
    debug!("Executing dry run");
    let simulated = client
        .simulate_transaction(tx.clone())
        .read_mask([
            SimulateField::EXECUTED_TRANSACTION_TRANSACTION_DIGEST,
            SimulateField::EXECUTED_TRANSACTION_EFFECTS_BCS,
            SimulateField::EXECUTED_TRANSACTION_EVENTS_EVENTS_BCS,
            SimulateField::EXECUTED_TRANSACTION_OBJECT_CHANGES,
            SimulateField::EXECUTED_TRANSACTION_BALANCE_CHANGES,
            SimulateField::EXECUTION_RESULT_EXECUTION_ERROR_SOURCE,
        ])
        .await?
        .into_inner();
    debug!("Finished executing dry run");
    Ok((tx, simulated))
}

/// Helper function to reduce code duplication for executing dry run
pub async fn execute_dry_run(
    context: &mut WalletContext,
    signer: Address,
    kind: TransactionKind,
    gas_budget: Option<u64>,
    gas_price: u64,
    gas_payment: Vec<ObjectReference>,
    sponsor: Option<Address>,
) -> Result<IotaClientCommandResult, anyhow::Error> {
    let (tx, simulated) = simulate_dry_run(
        context,
        signer,
        kind,
        gas_budget,
        gas_price,
        gas_payment,
        sponsor,
    )
    .await?;
    Ok(IotaClientCommandResult::DryRun(DryRunResult {
        simulated: Box::new(simulated),
        transaction: tx,
    }))
}

/// Call a dry run with the transaction data to estimate the gas budget.
/// The estimated gas budget is computed as following:
/// * the maximum between A and B, where:
///
/// A = computation cost + GAS_SAFE_OVERHEAD * reference gas price
/// B = computation cost + storage cost - storage rebate + GAS_SAFE_OVERHEAD *
/// reference gas price overhead
///
/// This gas estimate is computed exactly as in the TypeScript SDK
/// <https://github.com/iotaledger/iota/blob/3c4369270605f78a243842098b7029daf8d883d9/sdk/typescript/src/transactions/TransactionBlock.ts#L845-L858>
pub async fn estimate_gas_budget(
    context: &mut WalletContext,
    signer: Address,
    kind: TransactionKind,
    gas_price: u64,
    gas_payment: Vec<ObjectReference>,
    sponsor: Option<Address>,
) -> Result<u64, anyhow::Error> {
    let (_tx, simulated) =
        simulate_dry_run(context, signer, kind, None, gas_price, gas_payment, sponsor).await?;
    let rgp = context.get_reference_gas_price().await?;
    let effects = simulated.executed_transaction()?.effects()?.effects()?;
    Ok(estimate_gas_budget_from_gas_cost(
        effects.gas_cost_summary(),
        rgp,
    ))
}

/// Whether a dry run without `--gas-budget`, taking balance from gas coins the
/// caller gave, failed for lack of coin balance. An unset budget is filled in
/// with the gas coins' balance, up to the protocol maximum (`max_tx_gas`),
/// which can leave too little to split from the gas coin.
pub fn budget_took_the_gas_coins(
    result: &IotaClientCommandResult,
    gas_budget: Option<u64>,
    takes_from_given_gas_coins: bool,
) -> bool {
    if gas_budget.is_some() || !takes_from_given_gas_coins {
        return false;
    }
    // "Insufficient coin balance" is the Move abort message the coin framework
    // raises; both backends surface it only as text, so match it
    // case-insensitively rather than depending on the node's exact casing.
    let is_insufficient_balance =
        |error: &str| error.to_lowercase().contains("insufficient coin balance");
    match result {
        IotaClientCommandResult::DryRunLocal(output) => matches!(
            output.response.effects.status(),
            IotaExecutionStatus::Failure { error } if is_insufficient_balance(error)
        ),
        IotaClientCommandResult::DryRun(result) => result
            .simulated
            .executed_transaction()
            .ok()
            .and_then(|executed| executed.effects().ok())
            .and_then(|effects| effects.effects().ok())
            .is_some_and(|effects| {
                matches!(
                    effects.status(),
                    iota_sdk_types::ExecutionStatus::Failure {
                        error: iota_sdk_types::ExecutionError::InsufficientCoinBalance,
                        ..
                    }
                )
            }),
        _ => false,
    }
}

fn warn_if_budget_took_the_gas_coins(
    result: &IotaClientCommandResult,
    gas_budget: Option<u64>,
    takes_from_given_gas_coins: bool,
) {
    if budget_took_the_gas_coins(result, gas_budget, takes_from_given_gas_coins) {
        let warn_msg = "Without --gas-budget the dry run sets the budget to the gas coins' balance, up to the maximum budget, which can leave too little to take from the gas coin. Provide a lower --gas-budget, unless the gas coins hold less than the gas cost plus the amount taken from them; then no budget works.";
        warn!(warn_msg);
        eprintln!("{}", warn_msg.yellow().bold());
    }
}

/// Whether a command splits the gas coin or passes it to a Move call, the ways
/// a transaction takes balance from it.
fn takes_from_gas_coin(kind: &TransactionKind) -> bool {
    let TransactionKind::Programmable(ptb) = kind else {
        return false;
    };
    ptb.commands.iter().any(|command| match command {
        Command::SplitCoins(split) => split.coin == Argument::Gas,
        Command::MoveCall(call) => call.arguments.contains(&Argument::Gas),
        _ => false,
    })
}

pub fn estimate_gas_budget_from_gas_cost(
    gas_cost_summary: &GasCostSummary,
    reference_gas_price: u64,
) -> u64 {
    let safe_overhead = GAS_SAFE_OVERHEAD * reference_gas_price;
    let computation_cost_with_overhead = gas_cost_summary.computation_cost + safe_overhead;

    let gas_usage = gas_cost_summary.net_gas_usage() + safe_overhead as i64;
    computation_cost_with_overhead.max(if gas_usage < 0 { 0 } else { gas_usage as u64 })
}

/// The gas coins paying for a transaction, either as object IDs to be resolved
/// to their current references, or as references that must be used as-is (e.g.
/// the ones pinned by an already serialized transaction).
pub(crate) enum GasPayment {
    Ids(Vec<ObjectId>),
    Refs(Vec<ObjectReference>),
}

impl From<Vec<ObjectId>> for GasPayment {
    fn from(ids: Vec<ObjectId>) -> Self {
        Self::Ids(ids)
    }
}

impl From<Vec<ObjectReference>> for GasPayment {
    fn from(refs: Vec<ObjectReference>) -> Self {
        Self::Refs(refs)
    }
}

impl GasPayment {
    async fn resolve(self, context: &WalletContext) -> Result<Vec<ObjectReference>, anyhow::Error> {
        match self {
            Self::Refs(refs) => Ok(refs),
            // The gRPC client rejects a request without any object IDs
            Self::Ids(ids) if ids.is_empty() => Ok(Vec::new()),
            Self::Ids(ids) => context
                .get_grpc_client()
                .await?
                .object_references(ids)
                .await?
                .into_inner()
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map_err(Into::into),
        }
    }
}

/// Fetch the coin with the given ID over gRPC, as a reference pinning the
/// version its type was read at, and the `T` of its `Coin<T>`.
async fn grpc_coin(
    client: &GrpcClient,
    coin_id: ObjectId,
) -> Result<(ObjectReference, TypeTag), anyhow::Error> {
    let object = client
        .object(coin_id, None)
        .await?
        .ok_or_else(|| anyhow!("Coin {coin_id} does not exist"))?;
    let coin_type = object
        .opt_coin_type()
        .ok_or_else(|| anyhow!("Object {coin_id} is not a coin"))?
        .clone();

    Ok((object.object_ref(), coin_type))
}

/// Dry run, execute, or serialize a transaction.
///
/// This basically extracts the logical code for each command that deals with
/// dry run, executing, or serializing a transaction and puts it in a function
/// to reduce code duplication.
pub(crate) async fn dry_run_or_execute_or_serialize(
    signer: Address,
    tx_kind: TransactionKind,
    context: &mut WalletContext,
    gas_payment: impl Into<GasPayment>,
    gas_data: GasDataArgs,
    processing: TxProcessingArgs,
) -> Result<IotaClientCommandResult, anyhow::Error> {
    let GasDataArgs {
        gas_budget,
        gas_price,
        gas_sponsor,
    } = gas_data;

    let TxProcessingArgs {
        tx_digest,
        dry_run,
        dev_inspect,
        local,
        serialize_unsigned_transaction,
        serialize_signed_transaction,
        sender,
        // The sections (`--display`) the `ExecutedTransaction` result should
        // render; carried into the result so the display honors the selection.
        display,
        auth_call_args,
        auth_type_args,
        sponsor_auth_call_args,
        sponsor_auth_type_args,
    } = processing;
    ensure!(
        !serialize_unsigned_transaction || !serialize_signed_transaction,
        "Cannot specify both flags: --serialize-unsigned-transaction and --serialize-signed-transaction."
    );
    let signer = sender.unwrap_or(signer);

    ensure!(
        gas_sponsor.is_some_and(|s| s != signer)
            || (sponsor_auth_call_args.is_none() && sponsor_auth_type_args.is_none()),
        "--sponsor-auth-call-args and --sponsor-auth-type-args require --gas-sponsor with an address different from the sender."
    );

    let gas_payment = gas_payment.into().resolve(context).await?;
    let takes_from_given_gas_coins = !gas_payment.is_empty() && takes_from_gas_coin(&tx_kind);

    if local && dev_inspect {
        return execute_local_dev_inspect(
            context,
            signer,
            tx_kind,
            gas_budget,
            gas_price,
            gas_payment,
            gas_sponsor,
        )
        .await;
    }

    if local && dry_run {
        let result = execute_local_dry_run(
            context,
            signer,
            tx_kind,
            gas_budget,
            gas_price,
            gas_payment,
            gas_sponsor,
        )
        .await?;
        warn_if_budget_took_the_gas_coins(&result, gas_budget, takes_from_given_gas_coins);
        return Ok(result);
    }

    let gas_price = if let Some(gas_price) = gas_price {
        gas_price
    } else {
        context.get_reference_gas_price().await?
    };

    if dev_inspect {
        return execute_dev_inspect(
            context,
            signer,
            tx_kind,
            gas_budget,
            gas_price,
            gas_payment,
            gas_sponsor,
            None,
        )
        .await;
    }

    if dry_run {
        let result = execute_dry_run(
            context,
            signer,
            tx_kind,
            gas_budget,
            gas_price,
            gas_payment,
            gas_sponsor,
        )
        .await?;
        warn_if_budget_took_the_gas_coins(&result, gas_budget, takes_from_given_gas_coins);
        return Ok(result);
    }

    let gas_budget = match gas_budget {
        Some(gas_budget) => gas_budget,
        None => {
            debug!("Estimating gas budget");
            let budget = estimate_gas_budget(
                context,
                signer,
                tx_kind.clone(),
                gas_price,
                gas_payment.clone(),
                gas_sponsor,
            )
            .await?;
            debug!("Finished estimating gas budget");
            budget
        }
    };

    let client = context.get_client().await?;

    let gas_payment = if !gas_payment.is_empty() {
        gas_payment
    } else {
        let input_objects: Vec<_> = tx_kind
            .input_objects()?
            .iter()
            .filter_map(|o| match o {
                InputObjectKind::ImmOrOwnedMoveObject(object_ref) => Some(object_ref.object_id),
                _ => None,
            })
            .collect();

        let gas_payment = client
            .transaction_builder()
            .select_gas(
                gas_sponsor.unwrap_or(signer),
                None,
                gas_budget,
                input_objects,
                gas_price,
            )
            .await?;

        vec![gas_payment]
    };
    debug!("Preparing transaction data");
    let tx = Transaction::new_with_gas_coins_allow_sponsor(
        tx_kind,
        signer,
        gas_payment,
        gas_budget,
        gas_price,
        gas_sponsor.unwrap_or(signer),
    );
    debug!("Finished preparing transaction data");

    if serialize_unsigned_transaction {
        Ok(IotaClientCommandResult::SerializedUnsignedTransaction(tx))
    } else if tx_digest {
        Ok(IotaClientCommandResult::ComputeTransactionDigest(tx))
    } else {
        let grpc_client = context.get_grpc_client().await?;
        let sender_auth_args = build_auth_args_for_signing(
            &client,
            &grpc_client,
            signer,
            auth_call_args.as_ref(),
            auth_type_args.as_ref(),
        )
        .await?;

        let signature = sign_transaction(context, &tx, &tx.sender(), sender_auth_args).await?;

        let mut signatures = vec![signature];

        if let Some(gas_sponsor) = gas_sponsor {
            if gas_sponsor != signer {
                let sponsor_auth_args = build_auth_args_for_signing(
                    &client,
                    &grpc_client,
                    gas_sponsor,
                    sponsor_auth_call_args.as_ref(),
                    sponsor_auth_type_args.as_ref(),
                )
                .await?;
                let signature =
                    sign_transaction(context, &tx, &gas_sponsor, sponsor_auth_args).await?;

                signatures.push(signature);
            }
        }

        let sender_signed_tx = SenderSignedTransaction::new(tx, signatures);

        if serialize_signed_transaction {
            Ok(IotaClientCommandResult::SerializedSignedTransaction(
                sender_signed_tx,
            ))
        } else {
            let transaction = TransactionEnvelope::new(sender_signed_tx);
            debug!("Executing transaction: {:?}", transaction);
            let executed = context.execute_transaction_may_fail(transaction).await?;
            debug!("Transaction executed");
            // Preserve the CLI's non-zero exit on an on-chain execution failure
            // (scripts rely on it); `execute-signed-tx` keeps its own
            // show-the-result behavior.
            let effects = executed
                .effects()
                .and_then(|e| e.effects())
                .map_err(|e| anyhow!("missing effects in execution result: {e}"))?;
            if !matches!(effects.status(), iota_sdk_types::ExecutionStatus::Success) {
                let digest = effects.transaction_digest();
                // Resolve a Move abort into a readable Clever Error where possible.
                let grpc_client = context.get_grpc_client().await?;
                match crate::clever_error_rendering::render_clever_error_opt(
                    effects.status(),
                    &grpc_client,
                )
                .await
                {
                    Some(rendered) => {
                        bail!("Error executing transaction '{digest}': {rendered}")
                    }
                    None => bail!(
                        "Error executing transaction '{digest}': {:?}",
                        effects.status()
                    ),
                }
            }
            Ok(IotaClientCommandResult::ExecutedTransaction(
                ExecutedTransactionOutput {
                    executed: Box::new(executed),
                    sections: display,
                },
            ))
        }
    }
}

async fn execute_dev_inspect(
    context: &mut WalletContext,
    signer: Address,
    tx_kind: TransactionKind,
    gas_budget: Option<u64>,
    gas_price: u64,
    gas_objects: Vec<ObjectReference>,
    gas_sponsor: Option<Address>,
    skip_checks: Option<bool>,
) -> Result<IotaClientCommandResult, anyhow::Error> {
    let client = context.get_grpc_client().await?;

    // An unset gas budget is encoded as 0, which asks the node to estimate it
    // when the Move VM checks are relaxed.
    let tx = Transaction::new_with_gas_coins_allow_sponsor(
        tx_kind,
        signer,
        gas_objects,
        gas_budget.unwrap_or(0),
        gas_price,
        gas_sponsor.unwrap_or(signer),
    );
    let simulated = client
        .simulate_transaction(tx)
        .skip_checks(skip_checks.unwrap_or(true))
        .read_mask([
            SimulateField::EXECUTED_TRANSACTION_EFFECTS_BCS,
            SimulateField::EXECUTED_TRANSACTION_EVENTS_EVENTS_BCS,
            SimulateField::EXECUTION_RESULT_COMMAND_RESULTS,
            SimulateField::EXECUTION_RESULT_EXECUTION_ERROR_SOURCE,
        ])
        .await?
        .into_inner();
    Ok(IotaClientCommandResult::DevInspect(Box::new(simulated)))
}

pub(crate) fn parse_display_option(s: &str) -> Result<HashSet<DisplayOption>, String> {
    let mut options = HashSet::new();

    // Split the input string by commas and try to parse each part
    for part in s.split(',') {
        let part = part.trim(); // Trim whitespace
        match DisplayOption::from_str(part) {
            Ok(option) => {
                options.insert(option);
            }
            Err(_) => return Err(format!("Invalid display option: {part}")), /* Return error if
                                                                              * invalid */
        }
    }

    Ok(options)
}

/// Warn the user if the CLI does not match the version of current on-chain
/// protocol.
async fn check_protocol_version_and_warn(grpc_client: &GrpcClient) -> Result<(), anyhow::Error> {
    let on_chain_protocol_version = fetch_network_build_config(grpc_client)
        .await?
        .protocol_version
        .as_u64();
    let cli_protocol_version = ProtocolVersion::MAX.as_u64();

    if cli_protocol_version != on_chain_protocol_version {
        let warning_msg = format!(
            "[warning] The CLI's protocol version is {cli_protocol_version}, but the active \
            network's protocol version is {on_chain_protocol_version}."
        );
        let help_msg = if cli_protocol_version < on_chain_protocol_version {
            "Consider installing the latest version of the CLI - \
            https://docs.iota.org/developer/references/cli \n\n \
            If publishing/upgrading returns a dependency verification error, then install the \
            latest CLI version."
        } else {
            "Consider waiting for the network to have upgraded to the same version, \
            or using a previous version of the CLI for this operation."
        };

        eprintln!("{}", format!("{warning_msg}\n{help_msg}").yellow().bold())
    }

    Ok(())
}

/// Fetch move packages
async fn fetch_move_packages(
    grpc_client: &GrpcClient,
    immediate_dep_packages: &BTreeMap<Symbol, ObjectId>,
) -> Result<Vec<MovePackage>, anyhow::Error> {
    let package_ids: Vec<ObjectId> = immediate_dep_packages.values().copied().collect();
    if package_ids.is_empty() {
        return Ok(Vec::new());
    }
    // A map from id to pkg name for finding package names for error reporting.
    let pkg_id_to_name: BTreeMap<_, _> = immediate_dep_packages
        .iter()
        .map(|(name, id)| (id, name))
        .collect();

    // The default read mask includes the object BCS, from which the package is
    // reconstructed. Results come back in request order, one per id.
    let objects = grpc_client
        .objects(package_ids.iter().copied())
        .await?
        .into_inner();

    let mut packages = Vec::with_capacity(objects.len());
    for (id, result) in package_ids.iter().zip(objects) {
        let object = result
            .map_err(anyhow::Error::from)
            .and_then(|object| object.object().map_err(anyhow::Error::from))
            .with_context(|| {
                format!(
                    "Failed to fetch package {}",
                    pkg_id_to_name
                        .get(id)
                        .map_or("of unknown name", |name| name.as_str())
                )
            })?;
        let ObjectData::Package(package) = object.data() else {
            bail!("Object {id} is not a package");
        };
        packages.push(package.clone());
    }

    Ok(packages)
}

// Fetch the original ids of all the transitive dependencies of the immediate
// package dependencies
async fn trans_deps_original_ids(
    grpc_client: &GrpcClient,
    immediate_dep_packages: &BTreeMap<Symbol, ObjectId>,
) -> Result<BTreeSet<ObjectId>, anyhow::Error> {
    let pkgs = fetch_move_packages(grpc_client, immediate_dep_packages).await?;
    let linkage_table = pkgs
        .iter()
        .flat_map(|pkg| pkg.linkage_table().keys())
        .copied()
        .collect();

    Ok(linkage_table)
}

/// Filter out a package's dependencies which are not referenced in the source
/// code. The algorithm finds the immediate dependencies of this package, and
/// the original ids of each transitive dependencies for all these immediate
/// package dependencies. For packages that are not referenced in the source
/// code, they will be filtered out from the list of dependencies.
pub(crate) async fn pkg_tree_shake(
    grpc_client: &GrpcClient,
    with_unpublished_dependencies: bool,
    compiled_package: &mut CompiledPackage,
) -> Result<(), anyhow::Error> {
    // these are packages that are immediate dependencies of the root package
    let immediate_dep_packages =
        compiled_package.find_immediate_deps_pkgs_to_keep(with_unpublished_dependencies)?;

    // for every immediate dependency package, we need to use its linkage table to
    // determine its transitive dependencies and ensure that we keep the
    // required packages, so fetch those tables
    let trans_deps_orig_ids = trans_deps_original_ids(grpc_client, &immediate_dep_packages).await?;
    let pkg_name_to_orig_id: BTreeMap<_, _> = compiled_package
        .package
        .deps_compiled_units
        .iter()
        .map(|(pkg_name, module)| (*pkg_name, ObjectId::new(module.unit.address.into_bytes())))
        .collect();

    // for every published package in the original list of published dependencies,
    // get its original id and then check if that id exists in the linkage
    // table. If it does, then we need to keep this package. Similarly, all
    // immediate dep packages must stay
    compiled_package.dependency_ids.published.retain(|pkg, _| {
        immediate_dep_packages.contains_key(pkg)
            || pkg_name_to_orig_id
                .get(pkg)
                .is_some_and(|id| trans_deps_orig_ids.contains(id))
    });

    Ok(())
}

async fn select_coins_for_amount(
    amount: u64,
    sender: Address,
    context: &mut WalletContext,
) -> anyhow::Result<Vec<ObjectId>> {
    let mut coins = Vec::new();

    let mut gas_coins = context
        .gas_objects(sender)
        .await?
        .iter()
        // Ok to unwrap() since `gas_objects` guarantees gas
        .map(|(balance, object)| GasCoin::new(*object.object_ref().object_id(), *balance))
        .collect::<Vec<_>>();
    // Sort in ascending order
    gas_coins.sort_unstable_by_key(|c| c.value());
    let mut amount_remaining = amount;
    while amount_remaining > 0 {
        if let Some(coin) = gas_coins.pop() {
            amount_remaining = amount_remaining.saturating_sub(coin.value());
            coins.push(*coin.id());
        } else {
            anyhow::bail!(
                "insufficient funds for requested amount: {amount}, available: {}",
                amount - amount_remaining
            );
        }
    }

    Ok(coins)
}

/// Builds a `MoveAuthenticator` auth-args tuple for the given signer address.
///
/// Returns `None` when no `--auth-call-args` / `--auth-type-args` are provided.
/// Fetches the `AuthenticatorFunctionRefV1` bound to `address` so the correct
/// package/module/function is resolved per signer — required for abstract
/// accounts acting as either sender or gas sponsor.
pub(crate) async fn build_auth_args_for_signing(
    client: &IotaClient,
    grpc_client: &GrpcClient,
    address: Address,
    auth_call_args: Option<&Vec<String>>,
    auth_type_args: Option<&Vec<String>>,
) -> Result<Option<(Vec<CallArg>, Vec<TypeTag>)>, anyhow::Error> {
    if auth_call_args.is_none() && auth_type_args.is_none() {
        return Ok(None);
    }

    let auth_info = fetch_auth_info(grpc_client, address).await?;
    let (type_args, json_args) = process_auth_args(auth_call_args, auth_type_args, address)?;
    let call_args = resolve_auth_call_args(
        client,
        auth_info.value.package,
        &auth_info.value.module,
        &auth_info.value.function,
        &type_args,
        json_args,
    )
    .await?;
    Ok(Some((call_args, type_args)))
}

/// Resolves authentication call arguments, removing the signer arg added by
/// the VM.
pub(crate) async fn resolve_auth_call_args(
    client: &IotaClient,
    package: ObjectId,
    module: &str,
    function: &str,
    type_args: &[TypeTag],
    json_args: Vec<IotaJsonValue>,
) -> Result<Vec<CallArg>, anyhow::Error> {
    let mut call_args = client
        .transaction_builder()
        .resolve_and_check_json_args_to_call_args(
            package,
            &Identifier::from_str(module)?,
            &Identifier::from_str(function)?,
            type_args,
            json_args,
        )
        .await?;
    call_args.remove(0); // remove signer arg as it's added by the VM
    Ok(call_args)
}

/// Fetches AuthenticatorFunctionRefV1 for a signer.
pub(crate) async fn fetch_auth_info(
    grpc_client: &GrpcClient,
    signer: Address,
) -> Result<Field<AuthenticatorFunctionRefV1Key, AuthenticatorFunctionRefV1>, anyhow::Error> {
    let authenticator_function_ref_id =
        derive_authenticator_function_ref_v1_dynamic_field_id(signer)?;

    let object = grpc_client
        .objects([authenticator_function_ref_id])
        .read_mask(ObjectField::BCS)
        .await?
        .into_inner()
        .into_iter()
        .next()
        .ok_or_else(|| {
            anyhow!("AuthenticatorFunctionRefV1 object {authenticator_function_ref_id} not found")
        })??
        .object()?;

    match object.data() {
        ObjectData::Struct(move_struct) => Ok(bcs::from_bytes::<
            Field<AuthenticatorFunctionRefV1Key, AuthenticatorFunctionRefV1>,
        >(move_struct.contents())?),
        _ => bail!("invalid move type for AuthenticatorFunctionRefV1 object"),
    }
}

/// Processes authentication arguments.
pub(crate) fn process_auth_args(
    auth_call_args: Option<&Vec<String>>,
    auth_type_args: Option<&Vec<String>>,
    signer: Address,
) -> Result<(Vec<TypeTag>, Vec<IotaJsonValue>), anyhow::Error> {
    let type_args = auth_type_args
        .as_ref()
        .map(|args| {
            args.iter()
                .map(|arg| TypeTag::from_str(arg))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();

    let mut json_args: Vec<_> = auth_call_args
        .as_ref()
        .map(|args| {
            args.iter()
                .map(|arg| {
                    // Use bracket-aware parsing only for array-like args
                    // (e.g. "[0xAA,0xBBCC]"), so that nested vectors are
                    // correctly split. Everything else is kept as a JSON
                    // string, which the resolver handles for u64, hex
                    // bytes, addresses, object IDs, etc.
                    if arg.starts_with('[') {
                        IotaJsonValue::from_str(arg).unwrap_or_else(|_| {
                            IotaJsonValue::new(serde_json::to_value(arg).unwrap()).unwrap()
                        })
                    } else {
                        IotaJsonValue::new(serde_json::to_value(arg).unwrap()).unwrap()
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    json_args.insert(
        0,
        IotaJsonValue::new(serde_json::to_value(signer).unwrap()).unwrap(),
    );

    Ok((type_args, json_args))
}

/// Creates a MoveAuthenticator signature for account addresses.
async fn create_move_authenticator_signature(
    client: &IotaClient,
    grpc_client: &iota_grpc_client::GrpcClient,
    address: Address,
    auth_call_args: Option<&Vec<String>>,
    auth_type_args: Option<&Vec<String>>,
) -> Result<UserSignature, anyhow::Error> {
    let (call_args, type_args) =
        build_auth_args_for_signing(client, grpc_client, address, auth_call_args, auth_type_args)
            .await?
            .ok_or_else(|| anyhow!("auth args are required to create a MoveAuthenticator"))?;

    let initial_shared_version = get_shared_object_version(grpc_client, &address).await?;

    Ok(UserSignature::MoveAuthenticator(
        MoveAuthenticatorV1::new(
            call_args,
            type_args,
            SharedObjectReference::new(address.into(), initial_shared_version, false),
        )
        .into(),
    ))
}

/// Update the `Move.lock` file with automated address management info, taking
/// the published package details from a transaction response.
///
/// Resolves the chain identifier and active environment from `context` and
/// delegates to [`iota_package_management::update_lock_file_with_package_id`].
async fn update_lock_file(
    context: &WalletContext,
    command: LockCommand,
    install_dir: Option<PathBuf>,
    lock_file: Option<PathBuf>,
    executed: &iota_grpc_types::v1::transaction::ExecutedTransaction,
) -> Result<(), anyhow::Error> {
    use iota_grpc_types::v1::transaction::object_change::Kind as ObjectChangeKind;

    let (package_id, version) = executed
        .object_changes()
        .ok()
        .and_then(|changes| {
            changes.object_changes.iter().find_map(|change| {
                let ObjectChangeKind::Published(published) = change.kind.as_ref()? else {
                    return None;
                };
                Some((published.package_id().ok()?, published.version?))
            })
        })
        .context(
            "Expected a valid published package response but didn't see \
             one when attempting to update the `Move.lock`.",
        )?;
    let grpc_client = context.get_grpc_client().await.context(
        "Network issue: couldn't use client to connect to chain when updating Move.lock",
    )?;
    let chain_identifier = fetch_chain_id(&grpc_client)
        .await
        .context("Network issue: couldn't determine chain identifier for updating Move.lock")?;
    let env = context.active_env().context(
        "Could not resolve environment from active wallet context. \
         Try ensure `iota client active-env` is valid.",
    )?;

    iota_package_management::update_lock_file_with_package_id(
        chain_identifier,
        env.alias(),
        command,
        install_dir,
        lock_file,
        package_id,
        version,
    )
}

/// `items` in their order, with each object once: an object that occurs more
/// than once keeps the place of its first occurrence and the contents of its
/// highest version. Items `key` gives no object for are all kept.
fn newest_versions<T>(items: Vec<T>, key: impl Fn(&T) -> Option<(ObjectId, Version)>) -> Vec<T> {
    let mut positions: HashMap<ObjectId, usize> = HashMap::new();
    let mut kept: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        let Some((id, version)) = key(&item) else {
            kept.push(item);
            continue;
        };
        match positions.entry(id) {
            std::collections::hash_map::Entry::Occupied(position) => {
                let held = &mut kept[*position.get()];
                if key(held).is_some_and(|(_, held_version)| version > held_version) {
                    *held = item;
                }
            }
            std::collections::hash_map::Entry::Vacant(position) => {
                position.insert(kept.len());
                kept.push(item);
            }
        }
    }
    kept
}

#[cfg(test)]
mod tests_process_auth_args {
    use iota_sdk_types::Address;
    use serde_json::Value as JsonValue;

    use super::process_auth_args;

    #[test]
    fn test_no_args() {
        let signer = Address::ZERO;
        let (type_args, json_args) = process_auth_args(None, None, signer).unwrap();
        assert!(type_args.is_empty());
        // Should only contain the signer
        assert_eq!(json_args.len(), 1);
    }

    #[test]
    fn test_simple_hex_arg() {
        let signer = Address::ZERO;
        let args = vec!["0xAABBCC".to_string()];
        let (_, json_args) = process_auth_args(Some(&args), None, signer).unwrap();
        // signer + 1 arg
        assert_eq!(json_args.len(), 2);
        assert_eq!(
            json_args[1].to_json_value(),
            JsonValue::String("0xAABBCC".to_string())
        );
    }

    #[test]
    fn test_vector_arg() {
        let signer = Address::ZERO;
        let args = vec!["[0xAABBCC,0xDDEE]".to_string()];
        let (_, json_args) = process_auth_args(Some(&args), None, signer).unwrap();
        assert_eq!(json_args.len(), 2);
        let val = &json_args[1].to_json_value();
        assert!(val.is_array());
        let arr = val.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].as_str().unwrap(), "0xAABBCC");
        assert_eq!(arr[1].as_str().unwrap(), "0xDDEE");
    }

    #[test]
    fn test_triple_nested_vector() {
        let signer = Address::ZERO;
        // Simulates: vector<vector<vector<u8>>> with nested brackets
        let args = vec!["[[0xAA,0xBB],[0xCC]]".to_string()];
        let (_, json_args) = process_auth_args(Some(&args), None, signer).unwrap();
        assert_eq!(json_args.len(), 2);
        let val = &json_args[1].to_json_value();
        assert!(val.is_array());
        let outer = val.as_array().unwrap();
        assert_eq!(outer.len(), 2);
        // First inner array: ["0xAA", "0xBB"]
        assert!(outer[0].is_array());
        let first = outer[0].as_array().unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].as_str().unwrap(), "0xAA");
        assert_eq!(first[1].as_str().unwrap(), "0xBB");
        // Second inner array: ["0xCC"]
        assert!(outer[1].is_array());
        let second = outer[1].as_array().unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].as_str().unwrap(), "0xCC");
    }

    #[test]
    fn test_multiple_args_with_nested_vector() {
        let signer = Address::ZERO;
        // Simulates: merkle_root, merkle_proof (vector<vector<u8>>), signature
        let merkle_root = "0xABCD";
        let proof = "[0x1234,0x5678]";
        let signature = "0xEF01";
        let args = vec![
            merkle_root.to_string(),
            proof.to_string(),
            signature.to_string(),
        ];
        let (_, json_args) = process_auth_args(Some(&args), None, signer).unwrap();
        // signer + 3 args
        assert_eq!(json_args.len(), 4);
        // merkle_root is a string
        assert_eq!(
            json_args[1].to_json_value(),
            JsonValue::String(merkle_root.to_string())
        );
        // proof is an array
        let proof_val = &json_args[2].to_json_value();
        assert!(proof_val.is_array());
        assert_eq!(proof_val.as_array().unwrap().len(), 2);
        // signature is a string
        assert_eq!(
            json_args[3].to_json_value(),
            JsonValue::String(signature.to_string())
        );
    }

    #[test]
    fn test_type_args() {
        let signer = Address::ZERO;
        let type_args = vec!["u64".to_string(), "bool".to_string()];
        let (types, _) = process_auth_args(None, Some(&type_args), signer).unwrap();
        assert_eq!(types.len(), 2);
    }
}

#[cfg(test)]
mod tests_newest_versions {
    use super::*;

    /// An object that occurs again with a higher version keeps its first place
    /// with the newer contents; an older copy and items without an object are
    /// kept as they are.
    #[test]
    fn an_object_keeps_its_first_place_and_its_highest_version() {
        let (a, b) = (ObjectId::random(), ObjectId::random());
        let items = vec![
            Some((a, Version::from_u64(1), "a1")),
            None,
            Some((b, Version::from_u64(2), "b2")),
            Some((a, Version::from_u64(3), "a3")),
            Some((b, Version::from_u64(1), "b1")),
            None,
        ];

        let kept = newest_versions(items, |item| item.map(|(id, version, _)| (id, version)));
        let names: Vec<_> = kept
            .iter()
            .map(|item| item.map(|(_, _, name)| name))
            .collect();
        assert_eq!(names, [Some("a3"), None, Some("b2"), None]);
    }
}

#[cfg(test)]
mod tests_takes_from_gas_coin {
    use iota_sdk_types::{MoveCall, ProgrammableTransaction, SplitCoins, TransferObjects};

    use super::*;

    fn kind(command: Command) -> TransactionKind {
        TransactionKind::Programmable(ProgrammableTransaction {
            inputs: vec![],
            commands: vec![command],
        })
    }

    fn move_call(arguments: Vec<Argument>) -> Command {
        Command::MoveCall(MoveCall {
            package: ObjectId::FRAMEWORK,
            module: Identifier::new("pay").unwrap(),
            function: Identifier::new("split").unwrap(),
            type_arguments: vec![],
            arguments,
        })
    }

    #[test]
    fn splitting_the_gas_coin_or_passing_it_to_a_move_call_takes_from_it() {
        let split = |coin| {
            Command::SplitCoins(SplitCoins {
                coin,
                amounts: vec![Argument::Input(0)],
            })
        };
        assert!(takes_from_gas_coin(&kind(split(Argument::Gas))));
        assert!(takes_from_gas_coin(&kind(move_call(vec![
            Argument::Input(0),
            Argument::Gas
        ]))));

        assert!(!takes_from_gas_coin(&kind(split(Argument::Input(0)))));
        assert!(!takes_from_gas_coin(&kind(move_call(vec![
            Argument::Input(0)
        ]))));
    }

    #[test]
    fn transferring_the_whole_gas_coin_does_not_take_from_it() {
        let transfer = Command::TransferObjects(TransferObjects {
            objects: vec![Argument::Gas],
            address: Argument::Input(0),
        });
        assert!(!takes_from_gas_coin(&kind(transfer)));
    }
}
