// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::fmt::{self, Display, Formatter, Write};

use enum_dispatch::enum_dispatch;
use fastcrypto::encoding::{Base64, Encoding};
use futures::{Stream, StreamExt, stream::FuturesOrdered};
use iota_json::{IotaJsonValue, primitive_type};
use iota_package_resolver::{CleverError, ErrorConstants, Limits, PackageStore, Resolver};
use iota_sdk_types::{
    AccountClaimKind, Address, Argument, CanceledTransaction, ChangeEpoch, ChangeEpochV2,
    ChangeEpochV3, ChangeEpochV4, Command, ConsensusCommitDigest,
    ConsensusDeterminedVersionAssignments, EndOfEpochTransactionKind,
    ExecutionError as ExecutionFailureStatus, ExecutionStatus, GasCostSummary, GenesisObject,
    Identifier, MoveCall, ObjectDigest, ObjectId, ObjectReference, OwnedObjectReference, Owner,
    ProgrammableTransaction, SenderSignedTransaction, SharedObjectReference, Transaction,
    TransactionDenyRulesUpdateV2Kind, TransactionDigest, TransactionEffects, TransactionEvents,
    TransactionEventsDigest, TransactionKind, TransferObjects, TypeTag, UserSignature, Version,
    VersionAssignment, WriteKind,
};
use iota_types::{
    base_types::EpochId,
    effects::TransactionEffectsAPI,
    error::{ExecutionError, IotaError, IotaResult},
    event::EventID,
    iota_sdk_types_conversions::{identifier_sdk_to_core, type_tag_core_to_sdk},
    iota_serde::BigInt,
    layout_resolver::{LayoutResolver, get_layout_from_struct_tag},
    messages_checkpoint::CheckpointSequenceNumber,
    object::bounded_visitor::BoundedVisitor,
    parse_iota_type_tag,
    quorum_driver_types::ExecuteTransactionRequestType as NativeExecuteTransactionRequestType,
    storage::DeleteKind,
    transaction::{CallArg, InputObjectKind, TransactionAPI},
};
use move_binary_format::CompiledModule;
use move_bytecode_utils::module_cache::GetModule;
use move_core_types::{
    account_address::AccountAddress, annotated_value::MoveTypeLayout, language_storage::ModuleId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};
use strum::{Display, EnumString};
use tabled::{
    builder::Builder as TableBuilder,
    settings::{Panel as TablePanel, Style as TableStyle, style::HorizontalLine},
};

use crate::{
    IotaEvent, IotaEventID, IotaMoveValue, ObjectRefSchema, Page,
    balance_changes::BalanceChange,
    iota_gas_cost_summary::IotaGasCostSummary,
    iota_owner::OwnerSchema,
    iota_primitives::{
        Address as AddressSchema, Base58 as Base58Schema, Base64 as Base64Schema,
        ObjectId as ObjectIdSchema, SequenceNumberString as SequenceNumberStringSchema,
        SequenceNumberU64, TypeTag as TypeTagSchema, UserSignature as UserSignatureSchema,
    },
    object_changes::ObjectChange,
};

// similar to EpochId of iota-types but BigInt
pub type IotaEpochId = BigInt<u64>;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub enum ExecuteTransactionRequestType {
    WaitForEffectsCert,
    WaitForLocalExecution,
}

impl From<NativeExecuteTransactionRequestType> for ExecuteTransactionRequestType {
    fn from(request_type: NativeExecuteTransactionRequestType) -> Self {
        match request_type {
            NativeExecuteTransactionRequestType::WaitForEffectsCert => Self::WaitForEffectsCert,
            NativeExecuteTransactionRequestType::WaitForLocalExecution => {
                Self::WaitForLocalExecution
            }
        }
    }
}

impl From<ExecuteTransactionRequestType> for NativeExecuteTransactionRequestType {
    fn from(request_type: ExecuteTransactionRequestType) -> Self {
        match request_type {
            ExecuteTransactionRequestType::WaitForEffectsCert => Self::WaitForEffectsCert,
            ExecuteTransactionRequestType::WaitForLocalExecution => Self::WaitForLocalExecution,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
#[serde(
    rename_all = "camelCase",
    rename = "TransactionBlockResponseQuery",
    default
)]
pub struct IotaTransactionBlockResponseQuery {
    /// If None, no filter will be applied
    pub filter: Option<TransactionFilter>,
    /// config which fields to include in the response, by default only digest
    /// is included
    pub options: Option<IotaTransactionBlockResponseOptions>,
}

impl IotaTransactionBlockResponseQuery {
    pub fn new(
        filter: Option<TransactionFilter>,
        options: Option<IotaTransactionBlockResponseOptions>,
    ) -> Self {
        Self { filter, options }
    }

    pub fn new_with_filter(filter: TransactionFilter) -> Self {
        Self {
            filter: Some(filter),
            options: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Default)]
#[serde(
    rename_all = "camelCase",
    rename = "TransactionBlockResponseQuery",
    default
)]
pub struct IotaTransactionBlockResponseQueryV2 {
    /// If None, no filter will be applied
    pub filter: Option<TransactionFilterV2>,
    /// config which fields to include in the response, by default only digest
    /// is included
    pub options: Option<IotaTransactionBlockResponseOptions>,
}

impl IotaTransactionBlockResponseQueryV2 {
    pub fn new(
        filter: Option<TransactionFilterV2>,
        options: Option<IotaTransactionBlockResponseOptions>,
    ) -> Self {
        Self { filter, options }
    }

    pub fn new_with_filter(filter: TransactionFilterV2) -> Self {
        Self {
            filter: Some(filter),
            options: None,
        }
    }
}

pub type TransactionBlocksPage = Page<IotaTransactionBlockResponse, TransactionDigest>;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, Eq, PartialEq, Default)]
#[serde(
    rename_all = "camelCase",
    rename = "TransactionBlockResponseOptions",
    default
)]
pub struct IotaTransactionBlockResponseOptions {
    /// Whether to show transaction input data. Default to be False
    pub show_input: bool,
    /// Whether to show bcs-encoded transaction input data
    pub show_raw_input: bool,
    /// Whether to show transaction effects. Default to be False
    pub show_effects: bool,
    /// Whether to show transaction events. Default to be False
    pub show_events: bool,
    /// Whether to show object_changes. Default to be False
    pub show_object_changes: bool,
    /// Whether to show balance_changes. Default to be False
    pub show_balance_changes: bool,
    /// Whether to show raw transaction effects. Default to be False
    pub show_raw_effects: bool,
}

impl IotaTransactionBlockResponseOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn full_content() -> Self {
        Self {
            show_effects: true,
            show_input: true,
            show_raw_input: true,
            show_events: true,
            show_object_changes: true,
            show_balance_changes: true,
            // This field is added for graphql execution. We keep it false here
            // so current users of `full_content` will not get raw effects unexpectedly.
            show_raw_effects: false,
        }
    }

    pub fn with_input(mut self) -> Self {
        self.show_input = true;
        self
    }

    pub fn with_raw_input(mut self) -> Self {
        self.show_raw_input = true;
        self
    }

    pub fn with_effects(mut self) -> Self {
        self.show_effects = true;
        self
    }

    pub fn with_events(mut self) -> Self {
        self.show_events = true;
        self
    }

    pub fn with_balance_changes(mut self) -> Self {
        self.show_balance_changes = true;
        self
    }

    pub fn with_object_changes(mut self) -> Self {
        self.show_object_changes = true;
        self
    }

    pub fn with_raw_effects(mut self) -> Self {
        self.show_raw_effects = true;
        self
    }

    /// default to return `WaitForEffectsCert` unless some options require
    /// local execution
    pub fn default_execution_request_type(&self) -> NativeExecuteTransactionRequestType {
        // if people want effects or events, they typically want to wait for local
        // execution
        if self.require_effects() {
            NativeExecuteTransactionRequestType::WaitForLocalExecution
        } else {
            NativeExecuteTransactionRequestType::WaitForEffectsCert
        }
    }

    pub fn require_input(&self) -> bool {
        self.show_input || self.show_raw_input || self.show_object_changes
    }

    pub fn require_effects(&self) -> bool {
        self.show_effects
            || self.show_events
            || self.show_balance_changes
            || self.show_object_changes
            || self.show_raw_effects
    }

    pub fn only_digest(&self) -> bool {
        self == &Self::default()
    }
}

#[serde_as]
#[derive(Serialize, Deserialize, Debug, JsonSchema, Clone, Default)]
#[serde(rename_all = "camelCase", rename = "TransactionBlockResponse")]
pub struct IotaTransactionBlockResponse {
    #[serde_as(as = "Base58Schema")]
    #[schemars(with = "Base58Schema")]
    pub digest: TransactionDigest,
    /// Transaction input data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction: Option<IotaTransactionBlock>,
    /// BCS encoded [SenderSignedTransaction] that includes input object
    /// references returns empty array if `show_raw_transaction` is false
    #[serde_as(as = "Base64")]
    #[schemars(with = "Base64Schema")]
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub raw_transaction: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effects: Option<IotaTransactionBlockEffects>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<IotaTransactionBlockEvents>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_changes: Option<Vec<ObjectChange>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_changes: Option<Vec<BalanceChange>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub timestamp_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_local_execution: Option<bool>,
    /// The checkpoint number when this transaction was included and hence
    /// finalized. This is only returned in the read api, not in the
    /// transaction execution api.
    #[schemars(with = "Option<String>")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointSequenceNumber>,
    /// Why a requested field could not be filled. In a batch read, an unknown
    /// digest carries its not-found error here.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub errors: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub raw_effects: Vec<u8>,
}

impl IotaTransactionBlockResponse {
    pub fn new(digest: TransactionDigest) -> Self {
        Self {
            digest,
            ..Default::default()
        }
    }

    pub fn status_ok(&self) -> Option<bool> {
        self.effects.as_ref().map(|e| e.status().is_ok())
    }

    /// Get mutated objects if any
    pub fn mutated_objects(&self) -> impl Iterator<Item = ObjectReference> + '_ {
        self.object_changes.iter().flat_map(|obj_changes| {
            obj_changes
                .iter()
                .filter(|change| matches!(change, ObjectChange::Mutated { .. }))
                .map(|change| change.object_ref())
        })
    }
}

/// We are specifically ignoring events for now until events become more stable.
impl PartialEq for IotaTransactionBlockResponse {
    fn eq(&self, other: &Self) -> bool {
        self.transaction == other.transaction
            && self.effects == other.effects
            && self.timestamp_ms == other.timestamp_ms
            && self.confirmed_local_execution == other.confirmed_local_execution
            && self.checkpoint == other.checkpoint
    }
}

impl Display for IotaTransactionBlockResponse {
    fn fmt(&self, writer: &mut Formatter<'_>) -> fmt::Result {
        writeln!(writer, "Transaction Digest: {}", self.digest)?;

        if let Some(t) = &self.transaction {
            writeln!(writer, "{t}")?;
        }

        if let Some(e) = &self.effects {
            writeln!(writer, "{e}")?;
        }

        if let Some(e) = &self.events {
            writeln!(writer, "{e}")?;
        }

        if let Some(object_changes) = &self.object_changes {
            let mut builder = TableBuilder::default();
            let (
                mut created,
                mut deleted,
                mut mutated,
                mut published,
                mut transferred,
                mut wrapped,
                mut unwrapped,
            ) = (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);

            for obj in object_changes {
                match obj {
                    ObjectChange::Created { .. } => created.push(obj),
                    ObjectChange::Deleted { .. } => deleted.push(obj),
                    ObjectChange::Mutated { .. } => mutated.push(obj),
                    ObjectChange::Published { .. } => published.push(obj),
                    ObjectChange::Transferred { .. } => transferred.push(obj),
                    ObjectChange::Wrapped { .. } => wrapped.push(obj),
                    ObjectChange::Unwrapped { .. } => unwrapped.push(obj),
                };
            }

            write_obj_changes(created, "Created", &mut builder)?;
            write_obj_changes(deleted, "Deleted", &mut builder)?;
            write_obj_changes(mutated, "Mutated", &mut builder)?;
            write_obj_changes(published, "Published", &mut builder)?;
            write_obj_changes(transferred, "Transferred", &mut builder)?;
            write_obj_changes(wrapped, "Wrapped", &mut builder)?;
            write_obj_changes(unwrapped, "Unwrapped", &mut builder)?;

            let mut table = builder.build();
            table.with(TablePanel::header("Object Changes"));
            table.with(TableStyle::rounded().horizontals([HorizontalLine::new(
                1,
                TableStyle::modern().get_horizontal(),
            )]));
            writeln!(writer, "{table}")?;
        }

        if let Some(balance_changes) = &self.balance_changes {
            // Only build a table if the vector of balance changes is non-empty.
            // Empty balance changes occur, for example, for system transactions
            // like `ConsensusCommitPrologueV1`
            if !balance_changes.is_empty() {
                let mut builder = TableBuilder::default();
                for balance in balance_changes {
                    builder.push_record(vec![format!("{balance}")]);
                }
                let mut table = builder.build();
                table.with(TablePanel::header("Balance Changes"));
                table.with(TableStyle::rounded().horizontals([HorizontalLine::new(
                    1,
                    TableStyle::modern().get_horizontal(),
                )]));
                writeln!(writer, "{table}")?;
            } else {
                writeln!(writer, "╭────────────────────╮")?;
                writeln!(writer, "│ No balance changes │")?;
                writeln!(writer, "╰────────────────────╯")?;
            }
        }
        Ok(())
    }
}

fn write_obj_changes<T: Display>(
    values: Vec<T>,
    output_string: &str,
    builder: &mut TableBuilder,
) -> std::fmt::Result {
    if !values.is_empty() {
        builder.push_record(vec![format!("{output_string} Objects: ")]);
        for obj in values {
            builder.push_record(vec![format!("{obj}")]);
        }
    }
    Ok(())
}

pub fn get_new_package_obj_from_response(
    response: &IotaTransactionBlockResponse,
) -> Option<ObjectReference> {
    response.object_changes.as_ref().and_then(|changes| {
        changes
            .iter()
            .find(|change| matches!(change, ObjectChange::Published { .. }))
            .map(|change| change.object_ref())
    })
}

pub fn get_new_package_upgrade_cap_from_response(
    response: &IotaTransactionBlockResponse,
) -> Option<ObjectReference> {
    response.object_changes.as_ref().and_then(|changes| {
        changes
            .iter()
            .find(|change| {
                matches!(change, ObjectChange::Created {
                    owner: Owner::Address(_),
                    object_type,
                    ..
                } if object_type.is_upgrade_cap())
            })
            .map(|change| change.object_ref())
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename = "TransactionBlockKind", tag = "kind")]
pub enum IotaTransactionBlockKind {
    /// A system transaction used for initializing the initial state of the
    /// chain.
    Genesis(IotaGenesisTransaction),
    /// A system transaction marking the start of a series of transactions
    /// scheduled as part of a checkpoint
    ConsensusCommitPrologueV1(IotaConsensusCommitPrologueV1),
    /// A series of transactions where the results of one transaction can be
    /// used in future transactions
    ProgrammableTransaction(IotaProgrammableTransactionBlock),
    /// A transaction which updates global randomness state
    RandomnessStateUpdate(IotaRandomnessStateUpdate),
    /// A transaction which applies an add/remove delta to the on-chain
    /// transaction deny rules
    TransactionDenyRulesUpdate(IotaTransactionDenyRulesUpdate),
    /// The transaction which occurs only at the end of the epoch
    EndOfEpochTransaction(IotaEndOfEpochTransaction),
    /// A transaction that claims an on-chain account object
    ClaimAccount(IotaClaimAccountTransaction),
    /// A transaction which applies an add/remove delta to the on-chain
    /// transaction deny rules and names the switches that are on
    TransactionDenyRulesUpdateV2(IotaTransactionDenyRulesUpdateV2),
    // .. more transaction types go here
}

impl Display for IotaTransactionBlockKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut writer = String::new();
        match &self {
            Self::Genesis(_) => {
                writeln!(writer, "Transaction Kind: Genesis Transaction")?;
            }
            Self::ConsensusCommitPrologueV1(p) => {
                writeln!(writer, "Transaction Kind: Consensus Commit Prologue V1")?;
                writeln!(
                    writer,
                    "Epoch: {}, Round: {}, SubDagIndex: {:?}, Timestamp: {}, ConsensusCommitDigest: {}",
                    p.epoch,
                    p.round,
                    p.sub_dag_index,
                    p.commit_timestamp_ms,
                    p.consensus_commit_digest
                )?;
            }
            Self::ProgrammableTransaction(p) => {
                write!(writer, "Transaction Kind: Programmable")?;
                write!(writer, "{}", crate::displays::Pretty(p))?;
            }
            Self::RandomnessStateUpdate(_) => {
                writeln!(writer, "Transaction Kind: Randomness State Update")?;
            }
            Self::TransactionDenyRulesUpdate(_) => {
                writeln!(writer, "Transaction Kind: Transaction Deny Rules Update")?;
            }
            Self::EndOfEpochTransaction(_) => {
                writeln!(writer, "Transaction Kind: End of Epoch Transaction")?;
            }
            Self::ClaimAccount(claim) => {
                writeln!(writer, "Transaction Kind: Claim Account")?;
                match &claim.account_kind {
                    IotaAccountClaimKind::SmartAccount(smart) => {
                        writeln!(
                            writer,
                            "Account Kind: Smart Account, Public Key Scheme Flag: {}, Public Key: {}",
                            smart.public_key_scheme,
                            Base64::encode(&smart.public_key_raw_bytes)
                        )?;
                    }
                }
            }
            Self::TransactionDenyRulesUpdateV2(update) => {
                writeln!(writer, "Transaction Kind: Transaction Deny Rules Update V2")?;
                writeln!(
                    writer,
                    "Epoch: {}, Round: {}, Switches: [{}]",
                    update.epoch,
                    update.round,
                    update.switches.join(", ")
                )?;
            }
        }
        write!(f, "{writer}")
    }
}

impl IotaTransactionBlockKind {
    fn try_from_inner(
        tx: TransactionKind,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        match tx {
            TransactionKind::Genesis(g) => Ok(Self::Genesis(IotaGenesisTransaction {
                objects: g.objects.iter().map(GenesisObject::id).collect(),
                events: g
                    .events
                    .into_iter()
                    .enumerate()
                    .map(|(seq, _event)| EventID::from((tx_digest, seq as u64)))
                    .collect(),
            })),
            TransactionKind::ConsensusCommitPrologueV1(p) => Ok(Self::ConsensusCommitPrologueV1(
                IotaConsensusCommitPrologueV1 {
                    epoch: p.epoch,
                    round: p.round,
                    sub_dag_index: p.sub_dag_index,
                    commit_timestamp_ms: p.commit_timestamp_ms,
                    consensus_commit_digest: p.consensus_commit_digest,
                    consensus_determined_version_assignments: p
                        .consensus_determined_version_assignments
                        .try_into()?,
                },
            )),
            TransactionKind::Programmable(_) => {
                // This case is handled separately by the callers
                Err(anyhow::anyhow!(
                    "ProgrammableTransaction must be handled by the caller, not try_from_inner"
                ))
            }
            #[allow(deprecated)]
            TransactionKind::AuthenticatorStateUpdateV1Deprecated => {
                // Deprecated: Authenticator state (JWK) is deprecated and
                // was never enabled. These transaction kinds are retained
                // only for BCS enum variant compatibility.
                Err(anyhow::anyhow!(
                    "AuthenticatorStateUpdateV1 transactions are deprecated and were never created on IOTA"
                ))
            }
            TransactionKind::RandomnessStateUpdate(update) => {
                Ok(Self::RandomnessStateUpdate(IotaRandomnessStateUpdate {
                    epoch: update.epoch,
                    randomness_round: update.randomness_round.value(),
                    random_bytes: update.random_bytes,
                }))
            }
            TransactionKind::TransactionDenyRulesUpdate(update) => Ok(
                Self::TransactionDenyRulesUpdate(IotaTransactionDenyRulesUpdate {
                    epoch: update.epoch,
                    round: update.round,
                    added_addresses: update.added_addresses.into_iter().collect(),
                    removed_addresses: update.removed_addresses.into_iter().collect(),
                    added_objects: update.added_objects.into_iter().collect(),
                    removed_objects: update.removed_objects.into_iter().collect(),
                    added_packages: update.added_packages.into_iter().collect(),
                    removed_packages: update.removed_packages.into_iter().collect(),
                    package_publish_disabled: update.package_publish_disabled,
                    package_upgrade_disabled: update.package_upgrade_disabled,
                    shared_object_disabled: update.shared_object_disabled,
                    user_transaction_disabled: update.user_transaction_disabled,
                    receiving_objects_disabled: update.receiving_objects_disabled,
                    move_authenticator_disabled: update.move_authenticator_disabled,
                }),
            ),
            TransactionKind::EndOfEpoch(end_of_epoch_tx) => {
                Ok(Self::EndOfEpochTransaction(IotaEndOfEpochTransaction {
                    transactions: end_of_epoch_tx
                        .into_iter()
                        .map(|tx| {
                            Ok(match tx {
                                EndOfEpochTransactionKind::ChangeEpoch(e) => {
                                    IotaEndOfEpochTransactionKind::ChangeEpoch(e.into())
                                }
                                EndOfEpochTransactionKind::ChangeEpochV2(e) => {
                                    IotaEndOfEpochTransactionKind::ChangeEpochV2(e.into())
                                }
                                EndOfEpochTransactionKind::ChangeEpochV3(e) => {
                                    IotaEndOfEpochTransactionKind::ChangeEpochV2(e.into())
                                }
                                EndOfEpochTransactionKind::ChangeEpochV4(e) => {
                                    IotaEndOfEpochTransactionKind::ChangeEpochV2(e.into())
                                }
                                EndOfEpochTransactionKind::TransactionDenyRulesCreate => {
                                    IotaEndOfEpochTransactionKind::TransactionDenyRulesCreate
                                }
                                _ => anyhow::bail!("unknown EndOfEpochTransactionKind variant"),
                            })
                        })
                        .collect::<Result<_, anyhow::Error>>()?,
                }))
            }
            TransactionKind::ClaimAccount(claim_tx) => {
                let kind = match claim_tx.kind {
                    AccountClaimKind::SmartAccount(smart) => {
                        IotaAccountClaimKind::SmartAccount(IotaSmartAccountClaim {
                            public_key_scheme: smart.public_key_scheme,
                            public_key_raw_bytes: smart.public_key_raw_bytes,
                        })
                    }
                    _ => {
                        return Err(anyhow::anyhow!("unsupported AccountClaimKind variant"));
                    }
                };
                Ok(Self::ClaimAccount(IotaClaimAccountTransaction {
                    account_kind: kind,
                }))
            }
            TransactionKind::TransactionDenyRulesUpdateV2(update) => {
                let TransactionDenyRulesUpdateV2Kind::V2(update) = update else {
                    return Err(anyhow::anyhow!(
                        "unknown TransactionDenyRulesUpdateV2Kind variant"
                    ));
                };
                Ok(Self::TransactionDenyRulesUpdateV2(
                    IotaTransactionDenyRulesUpdateV2 {
                        epoch: update.epoch,
                        round: update.round,
                        added_addresses: update.added_addresses.into_iter().collect(),
                        removed_addresses: update.removed_addresses.into_iter().collect(),
                        added_objects: update.added_objects.into_iter().collect(),
                        removed_objects: update.removed_objects.into_iter().collect(),
                        added_packages: update.added_packages.into_iter().collect(),
                        removed_packages: update.removed_packages.into_iter().collect(),
                        switches: update.switches.into_iter().collect(),
                    },
                ))
            }
            _ => Err(anyhow::anyhow!("unknown TransactionKind variant")),
        }
    }

    fn try_from_with_module_cache(
        tx: TransactionKind,
        module_cache: &impl GetModule,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        match tx {
            TransactionKind::Programmable(p) => Ok(Self::ProgrammableTransaction(
                IotaProgrammableTransactionBlock::try_from_with_module_cache(p, module_cache)?,
            )),
            tx => Self::try_from_inner(tx, tx_digest),
        }
    }

    async fn try_from_with_package_resolver(
        tx: TransactionKind,
        package_resolver: &Resolver<impl PackageStore>,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        match tx {
            TransactionKind::Programmable(p) => Ok(Self::ProgrammableTransaction(
                IotaProgrammableTransactionBlock::try_from_with_package_resolver(
                    p,
                    package_resolver,
                )
                .await?,
            )),
            tx => Self::try_from_inner(tx, tx_digest),
        }
    }

    pub fn transaction_count(&self) -> usize {
        match self {
            Self::ProgrammableTransaction(p) => p.commands.len(),
            _ => 1,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Genesis(_) => "Genesis",
            Self::ConsensusCommitPrologueV1(_) => "ConsensusCommitPrologueV1",
            Self::ProgrammableTransaction(_) => "ProgrammableTransaction",
            Self::RandomnessStateUpdate(_) => "RandomnessStateUpdate",
            Self::TransactionDenyRulesUpdate(_) => "TransactionDenyRulesUpdate",
            Self::EndOfEpochTransaction(_) => "EndOfEpochTransaction",
            Self::ClaimAccount(_) => "ClaimAccount",
            Self::TransactionDenyRulesUpdateV2(_) => "TransactionDenyRulesUpdateV2",
        }
    }
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaChangeEpoch {
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch: EpochId,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub storage_charge: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub computation_charge: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub storage_rebate: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch_start_timestamp_ms: u64,
}

impl From<ChangeEpoch> for IotaChangeEpoch {
    fn from(e: ChangeEpoch) -> Self {
        Self {
            epoch: e.epoch,
            storage_charge: e.storage_charge,
            computation_charge: e.computation_charge,
            storage_rebate: e.storage_rebate,
            epoch_start_timestamp_ms: e.epoch_start_timestamp_ms,
        }
    }
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaChangeEpochV2 {
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch: EpochId,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub storage_charge: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub computation_charge: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub computation_charge_burned: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub storage_rebate: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch_start_timestamp_ms: u64,
    #[schemars(with = "Option<Vec<String>>")]
    #[serde_as(as = "Option<Vec<DisplayFromStr>>")]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub eligible_active_validators: Option<Vec<u64>>,
    #[schemars(with = "Option<Vec<String>>")]
    #[serde_as(as = "Option<Vec<DisplayFromStr>>")]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub scores: Option<Vec<u64>>,
}

impl From<ChangeEpochV2> for IotaChangeEpochV2 {
    fn from(e: ChangeEpochV2) -> Self {
        Self {
            epoch: e.epoch,
            storage_charge: e.storage_charge,
            computation_charge: e.computation_charge,
            computation_charge_burned: e.computation_charge_burned,
            storage_rebate: e.storage_rebate,
            epoch_start_timestamp_ms: e.epoch_start_timestamp_ms,
            eligible_active_validators: None,
            scores: None,
        }
    }
}

impl From<ChangeEpochV3> for IotaChangeEpochV2 {
    fn from(e: ChangeEpochV3) -> Self {
        Self {
            epoch: e.epoch,
            storage_charge: e.storage_charge,
            computation_charge: e.computation_charge,
            computation_charge_burned: e.computation_charge_burned,
            storage_rebate: e.storage_rebate,
            epoch_start_timestamp_ms: e.epoch_start_timestamp_ms,
            eligible_active_validators: Some(e.eligible_active_validators),
            scores: None,
        }
    }
}

impl From<ChangeEpochV4> for IotaChangeEpochV2 {
    fn from(e: ChangeEpochV4) -> Self {
        Self {
            epoch: e.epoch,
            storage_charge: e.storage_charge,
            computation_charge: e.computation_charge,
            computation_charge_burned: e.computation_charge_burned,
            storage_rebate: e.storage_rebate,
            epoch_start_timestamp_ms: e.epoch_start_timestamp_ms,
            eligible_active_validators: Some(e.eligible_active_validators),
            scores: Some(e.scores),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[enum_dispatch(IotaTransactionBlockEffectsAPI)]
#[serde(
    rename = "TransactionBlockEffects",
    rename_all = "camelCase",
    tag = "messageVersion"
)]
pub enum IotaTransactionBlockEffects {
    V1(IotaTransactionBlockEffectsV1),
}

#[enum_dispatch]
pub trait IotaTransactionBlockEffectsAPI {
    fn status(&self) -> &IotaExecutionStatus;
    fn into_status(self) -> IotaExecutionStatus;
    fn shared_objects(&self) -> &[ObjectReference];
    fn created(&self) -> &[OwnedObjectRef];
    fn mutated(&self) -> &[OwnedObjectRef];
    fn unwrapped(&self) -> &[OwnedObjectRef];
    fn deleted(&self) -> &[ObjectReference];
    fn unwrapped_then_deleted(&self) -> &[ObjectReference];
    fn wrapped(&self) -> &[ObjectReference];
    fn gas_object(&self) -> &OwnedObjectRef;
    fn events_digest(&self) -> Option<&TransactionEventsDigest>;
    fn dependencies(&self) -> &[TransactionDigest];
    fn executed_epoch(&self) -> EpochId;
    fn transaction_digest(&self) -> &TransactionDigest;
    fn gas_cost_summary(&self) -> &GasCostSummary;

    /// Return an iterator of mutated objects, but excluding the gas object.
    fn mutated_excluding_gas(&self) -> Vec<OwnedObjectRef>;
    fn modified_at_versions(&self) -> Vec<(ObjectId, Version)>;
    fn all_changed_objects(&self) -> Vec<(&OwnedObjectRef, WriteKind)>;
    fn all_deleted_objects(&self) -> Vec<(&ObjectReference, DeleteKind)>;
}

#[serde_as]
#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(
    rename = "TransactionBlockEffectsModifiedAtVersions",
    rename_all = "camelCase"
)]
pub struct IotaTransactionBlockEffectsModifiedAtVersions {
    #[serde_as(as = "ObjectIdSchema")]
    #[schemars(with = "ObjectIdSchema")]
    object_id: ObjectId,
    #[schemars(with = "SequenceNumberStringSchema")]
    #[serde_as(as = "SequenceNumberStringSchema")]
    sequence_number: Version,
}

/// The response from processing a transaction or a certified transaction
#[serde_as]
#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "TransactionBlockEffectsV1", rename_all = "camelCase")]
pub struct IotaTransactionBlockEffectsV1 {
    /// The status of the execution
    pub status: IotaExecutionStatus,
    /// The epoch when this transaction was executed.
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub executed_epoch: EpochId,
    #[schemars(with = "IotaGasCostSummary")]
    #[serde_as(as = "IotaGasCostSummary")]
    pub gas_used: GasCostSummary,
    /// The version that every modified (mutated or deleted) object had before
    /// it was modified by this transaction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modified_at_versions: Vec<IotaTransactionBlockEffectsModifiedAtVersions>,
    /// The object references of the shared objects used in this transaction.
    /// Empty if no shared objects were used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<ObjectRefSchema>")]
    #[serde_as(as = "Vec<ObjectRefSchema>")]
    pub shared_objects: Vec<ObjectReference>,
    /// The transaction digest
    #[serde_as(as = "Base58Schema")]
    #[schemars(with = "Base58Schema")]
    pub transaction_digest: TransactionDigest,
    /// ObjectRef and owner of new objects created.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created: Vec<OwnedObjectRef>,
    /// ObjectRef and owner of mutated objects, including gas object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutated: Vec<OwnedObjectRef>,
    /// ObjectRef and owner of objects that are unwrapped in this
    /// transaction. Unwrapped objects are objects that were wrapped into
    /// other objects in the past, and just got extracted out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unwrapped: Vec<OwnedObjectRef>,
    /// Object Refs of objects now deleted (the old refs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<ObjectRefSchema>")]
    #[serde_as(as = "Vec<ObjectRefSchema>")]
    pub deleted: Vec<ObjectReference>,
    /// Object refs of objects previously wrapped in other objects but now
    /// deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<ObjectRefSchema>")]
    #[serde_as(as = "Vec<ObjectRefSchema>")]
    pub unwrapped_then_deleted: Vec<ObjectReference>,
    /// Object refs of objects now wrapped in other objects.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<ObjectRefSchema>")]
    #[serde_as(as = "Vec<ObjectRefSchema>")]
    pub wrapped: Vec<ObjectReference>,
    /// The updated gas object reference. Have a dedicated field for convenient
    /// access. It's also included in mutated.
    pub gas_object: OwnedObjectRef,
    /// The digest of the events emitted during execution,
    /// can be None if the transaction does not emit any event.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde_as(as = "Option<Base58Schema>")]
    #[schemars(with = "Option<Base58Schema>")]
    pub events_digest: Option<TransactionEventsDigest>,
    /// The set of transaction digests this transaction depends on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde_as(as = "Vec<Base58Schema>")]
    #[schemars(with = "Vec<Base58Schema>")]
    pub dependencies: Vec<TransactionDigest>,
}

impl IotaTransactionBlockEffectsAPI for IotaTransactionBlockEffectsV1 {
    fn status(&self) -> &IotaExecutionStatus {
        &self.status
    }
    fn into_status(self) -> IotaExecutionStatus {
        self.status
    }
    fn shared_objects(&self) -> &[ObjectReference] {
        &self.shared_objects
    }
    fn created(&self) -> &[OwnedObjectRef] {
        &self.created
    }
    fn mutated(&self) -> &[OwnedObjectRef] {
        &self.mutated
    }
    fn unwrapped(&self) -> &[OwnedObjectRef] {
        &self.unwrapped
    }
    fn deleted(&self) -> &[ObjectReference] {
        &self.deleted
    }
    fn unwrapped_then_deleted(&self) -> &[ObjectReference] {
        &self.unwrapped_then_deleted
    }
    fn wrapped(&self) -> &[ObjectReference] {
        &self.wrapped
    }
    fn gas_object(&self) -> &OwnedObjectRef {
        &self.gas_object
    }
    fn events_digest(&self) -> Option<&TransactionEventsDigest> {
        self.events_digest.as_ref()
    }
    fn dependencies(&self) -> &[TransactionDigest] {
        &self.dependencies
    }

    fn executed_epoch(&self) -> EpochId {
        self.executed_epoch
    }

    fn transaction_digest(&self) -> &TransactionDigest {
        &self.transaction_digest
    }

    fn gas_cost_summary(&self) -> &GasCostSummary {
        &self.gas_used
    }

    fn mutated_excluding_gas(&self) -> Vec<OwnedObjectRef> {
        self.mutated
            .iter()
            .filter(|o| *o != &self.gas_object)
            .cloned()
            .collect()
    }

    fn modified_at_versions(&self) -> Vec<(ObjectId, Version)> {
        self.modified_at_versions
            .iter()
            .map(|v| (v.object_id, v.sequence_number))
            .collect::<Vec<_>>()
    }

    fn all_changed_objects(&self) -> Vec<(&OwnedObjectRef, WriteKind)> {
        self.mutated
            .iter()
            .map(|owner_ref| (owner_ref, WriteKind::Mutate))
            .chain(
                self.created
                    .iter()
                    .map(|owner_ref| (owner_ref, WriteKind::Create)),
            )
            .chain(
                self.unwrapped
                    .iter()
                    .map(|owner_ref| (owner_ref, WriteKind::Unwrap)),
            )
            .collect()
    }

    fn all_deleted_objects(&self) -> Vec<(&ObjectReference, DeleteKind)> {
        self.deleted
            .iter()
            .map(|r| (r, DeleteKind::Normal))
            .chain(
                self.unwrapped_then_deleted
                    .iter()
                    .map(|r| (r, DeleteKind::UnwrapThenDelete)),
            )
            .chain(self.wrapped.iter().map(|r| (r, DeleteKind::Wrap)))
            .collect()
    }
}

impl IotaTransactionBlockEffects {
    pub fn new_for_testing(
        transaction_digest: TransactionDigest,
        status: IotaExecutionStatus,
    ) -> Self {
        Self::V1(IotaTransactionBlockEffectsV1 {
            transaction_digest,
            status,
            gas_object: OwnedObjectRef {
                owner: Owner::Address(Address::random()),
                reference: iota_types::base_types::random_object_ref(),
            },
            executed_epoch: 0,
            modified_at_versions: vec![],
            gas_used: GasCostSummary::default(),
            shared_objects: vec![],
            created: vec![],
            mutated: vec![],
            unwrapped: vec![],
            deleted: vec![],
            unwrapped_then_deleted: vec![],
            wrapped: vec![],
            events_digest: None,
            dependencies: vec![],
        })
    }

    /// Construct the RPC view of the transaction effects.
    ///
    /// This differs from the `TryFrom<TransactionEffects>` implementation
    /// in that it tries to convert Move abort errors into human-readable form.
    /// This is referred to as clever error.
    pub async fn from_native_with_clever_error<S: PackageStore>(
        native: TransactionEffects,
        resolver: &Resolver<S>,
    ) -> Result<Self, anyhow::Error> {
        let clever_status =
            IotaExecutionStatus::from_native_with_clever_error(native.status().clone(), resolver)
                .await?;
        match native {
            TransactionEffects::V1(inner) => {
                let mut inner =
                    IotaTransactionBlockEffectsV1::try_from(TransactionEffects::V1(inner))?;
                inner.status = clever_status;
                Ok(inner.into())
            }
            _ => Err(anyhow::anyhow!("unknown TransactionEffects variant")),
        }
    }
}

impl TryFrom<TransactionEffects> for IotaTransactionBlockEffects {
    type Error = IotaError;

    fn try_from(native: TransactionEffects) -> Result<Self, Self::Error> {
        let effects = IotaTransactionBlockEffectsV1::try_from(native)
            .map_err(|e| IotaError::Unknown(e.to_string()))?;
        Ok(IotaTransactionBlockEffects::V1(effects))
    }
}

impl TryFrom<TransactionEffects> for IotaTransactionBlockEffectsV1 {
    type Error = anyhow::Error;

    fn try_from(native: TransactionEffects) -> Result<Self, Self::Error> {
        Ok(Self {
            status: native.status().clone().try_into()?,
            executed_epoch: native.epoch(),
            modified_at_versions: native
                .modified_at_versions()
                .into_iter()
                .map(|modified| IotaTransactionBlockEffectsModifiedAtVersions {
                    object_id: *modified.object_id(),
                    sequence_number: modified.version(),
                })
                .collect(),
            gas_used: native.gas_cost_summary().clone(),
            shared_objects: native
                .input_shared_objects()
                .into_iter()
                .map(|shared| shared.object_reference())
                .collect(),
            transaction_digest: *native.transaction_digest(),
            created: to_owned_ref(native.created()),
            mutated: to_owned_ref(native.mutated().to_vec()),
            unwrapped: to_owned_ref(native.unwrapped().to_vec()),
            deleted: native.deleted().to_vec(),
            unwrapped_then_deleted: native.unwrapped_then_deleted().to_vec(),
            wrapped: native.wrapped().to_vec(),
            gas_object: OwnedObjectRef {
                owner: *native.gas_object().owner(),
                reference: *native.gas_object().reference(),
            },
            events_digest: native.events_digest().copied(),
            dependencies: native.dependencies().to_vec(),
        })
    }
}

fn owned_objref_string(obj: &OwnedObjectRef) -> String {
    format!(
        " ┌──\n │ ID: {} \n │ Owner: {} \n │ Version: {} \n │ Digest: {}\n └──",
        obj.reference.object_id, obj.owner, obj.reference.version, obj.reference.digest
    )
}

fn objref_string(obj: &ObjectReference) -> String {
    format!(
        " ┌──\n │ ID: {} \n │ Version: {} \n │ Digest: {}\n └──",
        obj.object_id, obj.version, obj.digest
    )
}

impl Display for IotaTransactionBlockEffects {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut builder = TableBuilder::default();

        builder.push_record(vec![format!("Digest: {}", self.transaction_digest())]);
        builder.push_record(vec![format!("Status: {:?}", self.status())]);
        builder.push_record(vec![format!("Executed Epoch: {}", self.executed_epoch())]);

        if !self.created().is_empty() {
            builder.push_record(vec!["\nCreated Objects: ".to_string()]);

            for oref in self.created() {
                builder.push_record(vec![owned_objref_string(oref)]);
            }
        }

        if !self.mutated().is_empty() {
            builder.push_record(vec!["Mutated Objects: ".to_string()]);
            for oref in self.mutated() {
                builder.push_record(vec![owned_objref_string(oref)]);
            }
        }

        if !self.shared_objects().is_empty() {
            builder.push_record(vec!["Shared Objects: ".to_string()]);
            for oref in self.shared_objects() {
                builder.push_record(vec![objref_string(oref)]);
            }
        }

        if !self.deleted().is_empty() {
            builder.push_record(vec!["Deleted Objects: ".to_string()]);

            for oref in self.deleted() {
                builder.push_record(vec![objref_string(oref)]);
            }
        }

        if !self.wrapped().is_empty() {
            builder.push_record(vec!["Wrapped Objects: ".to_string()]);

            for oref in self.wrapped() {
                builder.push_record(vec![objref_string(oref)]);
            }
        }

        if !self.unwrapped().is_empty() {
            builder.push_record(vec!["Unwrapped Objects: ".to_string()]);
            for oref in self.unwrapped() {
                builder.push_record(vec![owned_objref_string(oref)]);
            }
        }

        builder.push_record(vec![format!(
            "Gas Object: \n{}",
            owned_objref_string(self.gas_object())
        )]);

        let gas_cost_summary = self.gas_cost_summary();
        builder.push_record(vec![format!(
            "Gas Cost Summary:\n   \
             Storage Cost: {} NANOS\n   \
             Computation Cost: {} NANOS\n   \
             Computation Cost Burned: {} NANOS\n   \
             Storage Rebate: {} NANOS\n   \
             Non-refundable Storage Fee: {} NANOS",
            gas_cost_summary.storage_cost,
            gas_cost_summary.computation_cost,
            gas_cost_summary.computation_cost_burned,
            gas_cost_summary.storage_rebate,
            gas_cost_summary.non_refundable_storage_fee,
        )]);

        let dependencies = self.dependencies();
        if !dependencies.is_empty() {
            builder.push_record(vec!["\nTransaction Dependencies:".to_string()]);
            for dependency in dependencies {
                builder.push_record(vec![format!("   {dependency}")]);
            }
        }

        let mut table = builder.build();
        table.with(TablePanel::header("Transaction Effects"));
        table.with(TableStyle::rounded().horizontals([HorizontalLine::new(
            1,
            TableStyle::modern().get_horizontal(),
        )]));
        write!(f, "{table}")
    }
}

#[serde_as]
#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DryRunTransactionBlockResponse {
    pub effects: IotaTransactionBlockEffects,
    pub events: IotaTransactionBlockEvents,
    pub object_changes: Vec<ObjectChange>,
    pub balance_changes: Vec<BalanceChange>,
    pub input: IotaTransactionBlockData,
    /// If an input object is congested, suggest a gas price to use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub suggested_gas_price: Option<u64>,
    pub execution_error_source: Option<String>,
}

#[derive(Eq, PartialEq, Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "TransactionBlockEvents", transparent)]
pub struct IotaTransactionBlockEvents {
    pub data: Vec<IotaEvent>,
}

impl IotaTransactionBlockEvents {
    pub fn try_from(
        mut events: TransactionEvents,
        tx_digest: TransactionDigest,
        timestamp_ms: Option<u64>,
        resolver: &mut dyn LayoutResolver,
    ) -> IotaResult<Self> {
        Ok(Self {
            data: events
                .drain(..)
                .enumerate()
                .map(|(seq, event)| {
                    let layout = resolver.get_annotated_layout(&event.struct_tag)?;
                    IotaEvent::try_from(event, tx_digest, seq as u64, timestamp_ms, layout)
                })
                .collect::<Result<_, _>>()?,
        })
    }

    // TODO: this is only called from the indexer. Remove this once indexer moves to
    // its own resolver.
    pub fn try_from_using_module_resolver(
        mut events: TransactionEvents,
        tx_digest: TransactionDigest,
        timestamp_ms: Option<u64>,
        resolver: &impl GetModule,
    ) -> IotaResult<Self> {
        Ok(Self {
            data: events
                .drain(..)
                .enumerate()
                .map(|(seq, event)| {
                    let layout = get_layout_from_struct_tag(event.struct_tag.clone(), resolver)?;
                    IotaEvent::try_from(event, tx_digest, seq as u64, timestamp_ms, layout)
                })
                .collect::<Result<_, _>>()?,
        })
    }
}

impl Display for IotaTransactionBlockEvents {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.data.is_empty() {
            writeln!(f, "╭─────────────────────────────╮")?;
            writeln!(f, "│ No transaction block events │")?;
            writeln!(f, "╰─────────────────────────────╯")
        } else {
            let mut builder = TableBuilder::default();

            for event in &self.data {
                builder.push_record(vec![format!("{event}")]);
            }

            let mut table = builder.build();
            table.with(TablePanel::header("Transaction Block Events"));
            table.with(TableStyle::rounded().horizontals([HorizontalLine::new(
                1,
                TableStyle::modern().get_horizontal(),
            )]));
            write!(f, "{table}")
        }
    }
}

// TODO: this file might not be the best place for this struct.
/// Additional arguments supplied to dev inspect beyond what is allowed in
/// today's API.
#[serde_as]
#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "DevInspectArgs", rename_all = "camelCase")]
pub struct DevInspectArgs {
    /// The sponsor of the gas for the transaction, might be different from the
    /// sender.
    #[serde_as(as = "Option<AddressSchema>")]
    #[schemars(with = "Option<AddressSchema>")]
    pub gas_sponsor: Option<Address>,
    /// The gas budget for the transaction.
    #[schemars(with = "Option<String>")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub gas_budget: Option<u64>,
    /// The gas objects used to pay for the transaction.
    #[schemars(with = "Option<Vec<ObjectRefSchema>>")]
    #[serde_as(as = "Option<Vec<ObjectRefSchema>>")]
    pub gas_objects: Option<Vec<ObjectReference>>,
    /// Whether to skip transaction checks for the transaction.
    pub skip_checks: Option<bool>,
    /// Whether to return the raw transaction data and effects.
    pub show_raw_txn_data_and_effects: Option<bool>,
}

/// The response from processing a dev inspect transaction
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "DevInspectResults", rename_all = "camelCase")]
pub struct DevInspectResults {
    /// Summary of effects that likely would be generated if the transaction is
    /// actually run. Note however, that not all dev-inspect transactions
    /// are actually usable as transactions so it might not be possible
    /// actually generate these effects from a normal transaction.
    pub effects: IotaTransactionBlockEffects,
    /// Events that likely would be generated if the transaction is actually
    /// run.
    pub events: IotaTransactionBlockEvents,
    /// Execution results (including return values) from executing the
    /// transactions
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<IotaExecutionResult>>,
    /// Execution error from executing the transactions
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The raw transaction data that was dev inspected.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub raw_txn_data: Vec<u8>,
    /// The raw effects of the transaction that was dev inspected.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub raw_effects: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "IotaExecutionResult", rename_all = "camelCase")]
pub struct IotaExecutionResult {
    /// The value of any arguments that were mutably borrowed.
    /// Non-mut borrowed values are not included
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<(IotaArgument, Vec<u8>, TypeTagSchema)>")]
    pub mutable_reference_outputs: Vec<(/* argument */ IotaArgument, Vec<u8>, IotaTypeTag)>,
    /// The return values from the transaction
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<(Vec<u8>, TypeTagSchema)>")]
    pub return_values: Vec<(Vec<u8>, IotaTypeTag)>,
}

impl IotaExecutionResult {
    fn into_stream_return_value_layouts<S: PackageStore>(
        self,
        package_resolver: &Resolver<S>,
    ) -> impl Stream<Item = anyhow::Result<(Vec<u8>, MoveTypeLayout)>> + use<'_, S> {
        self.return_values
            .into_iter()
            .map(|(bytes, iota_type_tag)| async {
                let type_tag = TypeTag::try_from(iota_type_tag)?;
                let move_type_layout = package_resolver.type_layout(type_tag).await?;
                Ok((bytes, move_type_layout))
            })
            .collect::<FuturesOrdered<_>>()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub enum IotaMoveViewCallResults {
    /// Execution error from executing the move view call
    #[serde(rename = "executionError")]
    Error(String),
    /// The return values of the move view function
    #[serde(rename = "functionReturnValues")]
    Results(Vec<IotaMoveValue>),
}

impl IotaMoveViewCallResults {
    /// Processes the dev-inspect results to produce the response
    /// of the move-view function call.
    pub async fn from_dev_inspect_results<S: PackageStore>(
        package_store: S,
        dev_inspect_results: DevInspectResults,
    ) -> anyhow::Result<Self> {
        if let Some(error) = dev_inspect_results.error {
            return Ok(Self::Error(error));
        }
        let Some(mut tx_execution_results) = dev_inspect_results.results else {
            return Ok(Self::Error("function call returned no values".into()));
        };
        let Some(execution_results) = tx_execution_results.pop() else {
            return Ok(Self::Error(
                "no results from move view function call".into(),
            ));
        };
        if !tx_execution_results.is_empty() {
            return Ok(Self::Error("multiple transactions executed".into()));
        }
        let mut move_call_results = Vec::with_capacity(execution_results.return_values.len());
        let package_resolver = Resolver::new_with_limits(package_store, Limits::default());
        let mut execution_results =
            execution_results.into_stream_return_value_layouts(&package_resolver);
        while let Some(result) = execution_results.next().await {
            let (bytes, move_type_layout) = result?;
            let move_value = BoundedVisitor::deserialize_value(&bytes, &move_type_layout)?;
            move_call_results.push(IotaMoveValue::from(move_value));
        }
        Ok(Self::Results(move_call_results))
    }

    pub fn into_return_values(self) -> Vec<IotaMoveValue> {
        match self {
            IotaMoveViewCallResults::Error(_) => Default::default(),
            IotaMoveViewCallResults::Results(values) => values,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            IotaMoveViewCallResults::Error(e) => Some(e.as_str()),
            IotaMoveViewCallResults::Results(_) => None,
        }
    }
}

type ExecutionResult = (
    // mutable_reference_outputs
    Vec<(Argument, Vec<u8>, TypeTag)>,
    // return_values
    Vec<(Vec<u8>, TypeTag)>,
);

impl DevInspectResults {
    pub fn new(
        effects: TransactionEffects,
        events: TransactionEvents,
        return_values: Result<Vec<ExecutionResult>, ExecutionError>,
        raw_txn_data: Vec<u8>,
        raw_effects: Vec<u8>,
        resolver: &mut dyn LayoutResolver,
    ) -> IotaResult<Self> {
        let tx_digest = *effects.transaction_digest();
        let mut error = None;
        let mut results = None;
        match return_values {
            Err(e) => error = Some(e.to_string()),
            Ok(srvs) => {
                results = Some(
                    srvs.into_iter()
                        .map(|srv| {
                            let (mutable_reference_outputs, return_values) = srv;
                            let mutable_reference_outputs = mutable_reference_outputs
                                .into_iter()
                                .map(|(a, bytes, tag)| {
                                    Ok((IotaArgument::try_from(a)?, bytes, IotaTypeTag::from(tag)))
                                })
                                .collect::<Result<_, anyhow::Error>>()?;
                            let return_values = return_values
                                .into_iter()
                                .map(|(bytes, tag)| (bytes, IotaTypeTag::from(tag)))
                                .collect();
                            Ok(IotaExecutionResult {
                                mutable_reference_outputs,
                                return_values,
                            })
                        })
                        .collect::<Result<_, anyhow::Error>>()
                        .map_err(|e| IotaError::Unknown(e.to_string()))?,
                )
            }
        };
        Ok(Self {
            effects: effects.try_into()?,
            events: IotaTransactionBlockEvents::try_from(events, tx_digest, None, resolver)?,
            results,
            error,
            raw_txn_data,
            raw_effects,
        })
    }
}

#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub enum IotaTransactionBlockBuilderMode {
    /// Regular IOTA Transactions that are committed on chain
    Commit,
    /// Simulated transaction that allows calling any Move function with
    /// arbitrary values.
    DevInspect,
}

#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "ExecutionStatus", rename_all = "camelCase", tag = "status")]
pub enum IotaExecutionStatus {
    // Gas used in the success case.
    Success,
    // Gas used in the failed case, and the error.
    Failure { error: String },
}

impl IotaExecutionStatus {
    /// Construct the RPC view of the execution status.
    ///
    /// This differs from the `TryFrom<ExecutionStatus>` implementation
    /// in that it tries to convert Move abort errors into human-readable form.
    /// This is referred to as clever error.
    pub async fn from_native_with_clever_error<S: PackageStore>(
        native: ExecutionStatus,
        resolver: &Resolver<S>,
    ) -> Result<Self, anyhow::Error> {
        match native {
            ExecutionStatus::Failure {
                error,
                command: Some(mut command_index),
            } => {
                let error = 'error: {
                    let ExecutionFailureStatus::MoveAbort { location, code } = &error else {
                        break 'error error.to_string();
                    };
                    let fname_string = if let Some(fname) = &location.function_name {
                        format!("::{fname}'")
                    } else {
                        "'".to_string()
                    };

                    let module_id = ModuleId::new(
                        AccountAddress::from(location.package.into_bytes()),
                        identifier_sdk_to_core(&location.module),
                    );

                    let Some(CleverError {
                        module_id,
                        source_line_number,
                        error_info,
                        error_code,
                    }) = resolver
                        .resolve_clever_error(module_id.clone(), *code)
                        .await
                    else {
                        break 'error format!(
                            "from '{}{fname_string} (instruction {}), abort code: {code}",
                            module_id.to_canonical_display(true),
                            location.instruction,
                        );
                    };

                    let error_code_str = match error_code {
                        Some(code) => format!("(code = {code})"),
                        None => String::new(),
                    };

                    match error_info {
                        ErrorConstants::Rendered {
                            identifier,
                            constant,
                        } => {
                            format!(
                                "from '{}{fname_string} (line {source_line_number}), abort{error_code_str} '{identifier}': {constant}",
                                module_id.to_canonical_display(true)
                            )
                        }
                        ErrorConstants::Raw { identifier, bytes } => {
                            let const_str = Base64::encode(bytes);
                            format!(
                                "from '{}{fname_string} (line {source_line_number}), abort{error_code_str} '{identifier}': {const_str}",
                                module_id.to_canonical_display(true)
                            )
                        }
                        ErrorConstants::None => {
                            format!(
                                "from '{}{fname_string} (line {source_line_number}){}",
                                module_id.to_canonical_display(true),
                                match error_code {
                                    Some(code) => format!(" abort(code = {code})"),
                                    None => String::new(),
                                }
                            )
                        }
                    }
                };
                // Convert the command index into an ordinal.
                command_index += 1;
                let suffix = match command_index % 10 {
                    1 if command_index % 100 != 11 => "st",
                    2 if command_index % 100 != 12 => "nd",
                    3 if command_index % 100 != 13 => "rd",
                    _ => "th",
                };
                Ok(IotaExecutionStatus::Failure {
                    error: format!("Error in {command_index}{suffix} command, {error}"),
                })
            }
            _ => native.try_into(),
        }
    }
}

impl Display for IotaExecutionStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Success => write!(f, "success"),
            Self::Failure { error } => write!(f, "failure due to {error}"),
        }
    }
}

impl IotaExecutionStatus {
    pub fn is_ok(&self) -> bool {
        matches!(self, IotaExecutionStatus::Success)
    }
    pub fn is_err(&self) -> bool {
        matches!(self, IotaExecutionStatus::Failure { .. })
    }
}

impl TryFrom<ExecutionStatus> for IotaExecutionStatus {
    type Error = anyhow::Error;

    fn try_from(status: ExecutionStatus) -> Result<Self, Self::Error> {
        Ok(match status {
            ExecutionStatus::Success => Self::Success,
            ExecutionStatus::Failure {
                error,
                command: None,
            } => Self::Failure {
                error: error.to_string(),
            },
            ExecutionStatus::Failure {
                error,
                command: Some(idx),
            } => Self::Failure {
                error: format!("{error} in command {idx}"),
            },
            _ => anyhow::bail!("unknown ExecutionStatus variant"),
        })
    }
}

fn to_owned_ref(owned_refs: Vec<OwnedObjectReference>) -> Vec<OwnedObjectRef> {
    owned_refs
        .into_iter()
        .map(|owned| OwnedObjectRef {
            owner: *owned.owner(),
            reference: *owned.reference(),
        })
        .collect()
}

#[serde_as]
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[serde(rename = "GasData", rename_all = "camelCase")]
pub struct IotaGasData {
    #[schemars(with = "Vec<ObjectRefSchema>")]
    #[serde_as(as = "Vec<ObjectRefSchema>")]
    pub payment: Vec<ObjectReference>,
    #[serde_as(as = "AddressSchema")]
    #[schemars(with = "AddressSchema")]
    pub owner: Address,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub price: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub budget: u64,
}

impl Display for IotaGasData {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(f, "Gas Owner: {}", self.owner)?;
        writeln!(f, "Gas Budget: {} NANOS", self.budget)?;
        writeln!(f, "Gas Price: {} NANOS", self.price)?;
        writeln!(f, "Gas Payment:")?;
        for payment in &self.payment {
            write!(f, "{} ", objref_string(payment))?;
        }
        writeln!(f)
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[enum_dispatch(IotaTransactionBlockDataAPI)]
#[serde(
    rename = "TransactionBlockData",
    rename_all = "camelCase",
    tag = "messageVersion"
)]
pub enum IotaTransactionBlockData {
    V1(IotaTransactionBlockDataV1),
}

#[enum_dispatch]
pub trait IotaTransactionBlockDataAPI {
    fn transaction(&self) -> &IotaTransactionBlockKind;
    fn sender(&self) -> &Address;
    fn gas_data(&self) -> &IotaGasData;
}

#[serde_as]
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[serde(rename = "TransactionBlockDataV1", rename_all = "camelCase")]
pub struct IotaTransactionBlockDataV1 {
    pub transaction: IotaTransactionBlockKind,
    #[serde_as(as = "AddressSchema")]
    #[schemars(with = "AddressSchema")]
    pub sender: Address,
    pub gas_data: IotaGasData,
}

impl IotaTransactionBlockDataAPI for IotaTransactionBlockDataV1 {
    fn transaction(&self) -> &IotaTransactionBlockKind {
        &self.transaction
    }
    fn sender(&self) -> &Address {
        &self.sender
    }
    fn gas_data(&self) -> &IotaGasData {
        &self.gas_data
    }
}

impl IotaTransactionBlockData {
    pub fn move_calls(&self) -> Vec<&IotaProgrammableMoveCall> {
        match self {
            Self::V1(data) => match &data.transaction {
                IotaTransactionBlockKind::ProgrammableTransaction(pt) => pt
                    .commands
                    .iter()
                    .filter_map(|command| match command {
                        IotaCommand::MoveCall(c) => Some(&**c),
                        _ => None,
                    })
                    .collect(),
                _ => vec![],
            },
        }
    }

    fn try_from_inner(
        tx: Transaction,
        transaction: IotaTransactionBlockKind,
    ) -> Result<Self, anyhow::Error> {
        let message_version = tx.message_version();
        let sender = tx.sender();
        let gas_data = IotaGasData {
            payment: tx.gas().to_vec(),
            owner: tx.gas_owner(),
            price: tx.gas_price(),
            budget: tx.gas_budget(),
        };

        match message_version {
            1 => Ok(IotaTransactionBlockData::V1(IotaTransactionBlockDataV1 {
                transaction,
                sender,
                gas_data,
            })),
            _ => Err(anyhow::anyhow!(
                "Support for Transaction version {message_version} not implemented"
            )),
        }
    }

    pub fn try_from_with_module_cache(
        tx: Transaction,
        module_cache: &impl GetModule,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        let transaction = IotaTransactionBlockKind::try_from_with_module_cache(
            tx.kind().clone(),
            module_cache,
            tx_digest,
        )?;
        Self::try_from_inner(tx, transaction)
    }

    pub async fn try_from_with_package_resolver(
        tx: Transaction,
        package_resolver: &Resolver<impl PackageStore>,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        let transaction = IotaTransactionBlockKind::try_from_with_package_resolver(
            tx.kind().clone(),
            package_resolver,
            tx_digest,
        )
        .await?;
        Self::try_from_inner(tx, transaction)
    }
}

impl Display for IotaTransactionBlockData {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::V1(data) => {
                writeln!(f, "Sender: {}", data.sender)?;
                writeln!(f, "{}", self.gas_data())?;
                writeln!(f, "{}", data.transaction)
            }
        }
    }
}

#[serde_as]
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[serde(rename = "TransactionBlock", rename_all = "camelCase")]
pub struct IotaTransactionBlock {
    pub data: IotaTransactionBlockData,
    #[serde_as(as = "Vec<UserSignatureSchema>")]
    #[schemars(with = "Vec<UserSignatureSchema>")]
    pub tx_signatures: Vec<UserSignature>,
}

impl IotaTransactionBlock {
    pub fn try_from(
        tx: SenderSignedTransaction,
        module_cache: &impl GetModule,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        Ok(Self {
            data: IotaTransactionBlockData::try_from_with_module_cache(
                tx.transaction().clone(),
                module_cache,
                tx_digest,
            )?,
            tx_signatures: tx.signatures().to_vec(),
        })
    }

    // TODO: the IotaTransactionBlock `try_from` can be removed after cleaning up
    // indexer v1, so are the related `try_from` methods for nested structs like
    // IotaTransactionBlockData etc.
    pub async fn try_from_with_package_resolver(
        tx: SenderSignedTransaction,
        package_resolver: &Resolver<impl PackageStore>,
        tx_digest: TransactionDigest,
    ) -> Result<Self, anyhow::Error> {
        Ok(Self {
            data: IotaTransactionBlockData::try_from_with_package_resolver(
                tx.transaction().clone(),
                package_resolver,
                tx_digest,
            )
            .await?,
            tx_signatures: tx.signatures().to_vec(),
        })
    }
}

impl Display for IotaTransactionBlock {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut builder = TableBuilder::default();

        builder.push_record(vec![format!("{}", self.data)]);
        builder.push_record(vec!["Signatures:".to_string()]);
        for tx_sig in &self.tx_signatures {
            builder.push_record(vec![format!(
                "   {}\n",
                match tx_sig {
                    UserSignature::Simple(sig) =>
                        Base64::from_bytes(sig.signature_bytes()).encoded(),
                    // the signatures for multisig and zklogin
                    // are not suited to be parsed out. they
                    // should be interpreted as a whole
                    _ => Base64::from_bytes(&tx_sig.to_bytes()).encoded(),
                }
            )]);
        }

        let mut table = builder.build();
        table.with(TablePanel::header("Transaction Data"));
        table.with(TableStyle::rounded().horizontals([HorizontalLine::new(
            1,
            TableStyle::modern().get_horizontal(),
        )]));
        write!(f, "{table}")
    }
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaGenesisTransaction {
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    #[schemars(with = "Vec<ObjectIdSchema>")]
    pub objects: Vec<ObjectId>,
    #[schemars(with = "Vec<IotaEventID>")]
    pub events: Vec<EventID>,
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaConsensusCommitPrologueV1 {
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch: u64,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub round: u64,
    #[schemars(with = "Option<String>")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub sub_dag_index: Option<u64>,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub commit_timestamp_ms: u64,
    #[serde_as(as = "Base58Schema")]
    #[schemars(with = "Base58Schema")]
    pub consensus_commit_digest: ConsensusCommitDigest,
    pub consensus_determined_version_assignments: IotaConsensusDeterminedVersionAssignments,
}

/// Uses an enum to allow for future expansion of the
/// ConsensusDeterminedVersionAssignments.
#[serde_as]
#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ConsensusDeterminedVersionAssignments")]
pub enum IotaConsensusDeterminedVersionAssignments {
    // Cancelled transaction version assignment.
    CancelledTransactions(
        #[serde_as(as = "Vec<(Base58Schema, Vec<(ObjectIdSchema, serde_with::Same)>)>")]
        #[schemars(with = "Vec<(Base58Schema, Vec<(ObjectIdSchema, SequenceNumberU64)>)>")]
        Vec<(TransactionDigest, Vec<(ObjectId, SequenceNumberU64)>)>,
    ),
}

impl TryFrom<ConsensusDeterminedVersionAssignments> for IotaConsensusDeterminedVersionAssignments {
    type Error = anyhow::Error;

    fn try_from(
        consensus_determined_version_assignments: ConsensusDeterminedVersionAssignments,
    ) -> Result<Self, Self::Error> {
        Ok(match consensus_determined_version_assignments {
            ConsensusDeterminedVersionAssignments::CanceledTransactions {
                canceled_transactions,
            } => IotaConsensusDeterminedVersionAssignments::CancelledTransactions(
                canceled_transactions
                    .into_iter()
                    .map(|cancelled| {
                        (
                            cancelled.digest,
                            cancelled
                                .version_assignments
                                .into_iter()
                                .map(|va| (va.object_id, va.version.into()))
                                .collect(),
                        )
                    })
                    .collect(),
            ),
            _ => anyhow::bail!("unknown ConsensusDeterminedVersionAssignments variant"),
        })
    }
}

impl From<IotaConsensusDeterminedVersionAssignments> for ConsensusDeterminedVersionAssignments {
    fn from(
        iota_consensus_determined_version_assignments: IotaConsensusDeterminedVersionAssignments,
    ) -> Self {
        match iota_consensus_determined_version_assignments {
            IotaConsensusDeterminedVersionAssignments::CancelledTransactions(assignments) => {
                ConsensusDeterminedVersionAssignments::CanceledTransactions {
                    canceled_transactions: assignments
                        .into_iter()
                        .map(|(digest, version_assignments)| CanceledTransaction {
                            digest,
                            version_assignments: version_assignments
                                .into_iter()
                                .map(|(object_id, version)| VersionAssignment {
                                    object_id,
                                    version: version.into(),
                                })
                                .collect(),
                        })
                        .collect(),
                }
            }
        }
    }
}

/// A transaction that claims the sender's address as an account object.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaClaimAccountTransaction {
    /// The type of account created by the claim.
    pub account_kind: IotaAccountClaimKind,
}

/// The type of account created by an `IotaClaimAccountTransaction`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum IotaAccountClaimKind {
    SmartAccount(IotaSmartAccountClaim),
}

/// Parameters the claimed `SmartAccount` was created with.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaSmartAccountClaim {
    /// Signature scheme flag of the public key of the claimed address
    /// (0=Ed25519, 1=Secp256k1, 2=Secp256r1, 3=MultiSig, 6=Passkey).
    pub public_key_scheme: u8,
    /// Raw public key bytes of the claimed address, without the scheme flag
    /// prefix. For MultiSig this is a BCS-encoded multisig public key.
    #[serde_as(as = "Base64")]
    #[schemars(with = "Base64Schema")]
    pub public_key_raw_bytes: Vec<u8>,
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaRandomnessStateUpdate {
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch: u64,

    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub randomness_round: u64,
    pub random_bytes: Vec<u8>,
}

/// The add/remove delta a `TransactionDenyRulesUpdate` system transaction
/// applies to the on-chain transaction deny rules; the switch states are
/// absolute.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaTransactionDenyRulesUpdate {
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch: u64,

    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub round: u64,
    #[schemars(with = "Vec<AddressSchema>")]
    #[serde_as(as = "Vec<AddressSchema>")]
    pub added_addresses: Vec<Address>,
    #[schemars(with = "Vec<AddressSchema>")]
    #[serde_as(as = "Vec<AddressSchema>")]
    pub removed_addresses: Vec<Address>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub added_objects: Vec<ObjectId>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub removed_objects: Vec<ObjectId>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub added_packages: Vec<ObjectId>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub removed_packages: Vec<ObjectId>,
    pub package_publish_disabled: bool,
    pub package_upgrade_disabled: bool,
    pub shared_object_disabled: bool,
    pub user_transaction_disabled: bool,
    pub receiving_objects_disabled: bool,
    pub move_authenticator_disabled: bool,
}

/// The add/remove delta a `TransactionDenyRulesUpdateV2` system transaction
/// applies to the on-chain transaction deny rules, and the names of the
/// switches that are on after it.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaTransactionDenyRulesUpdateV2 {
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub epoch: u64,

    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub round: u64,
    #[schemars(with = "Vec<AddressSchema>")]
    #[serde_as(as = "Vec<AddressSchema>")]
    pub added_addresses: Vec<Address>,
    #[schemars(with = "Vec<AddressSchema>")]
    #[serde_as(as = "Vec<AddressSchema>")]
    pub removed_addresses: Vec<Address>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub added_objects: Vec<ObjectId>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub removed_objects: Vec<ObjectId>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub added_packages: Vec<ObjectId>,
    #[schemars(with = "Vec<ObjectIdSchema>")]
    #[serde_as(as = "Vec<ObjectIdSchema>")]
    pub removed_packages: Vec<ObjectId>,
    pub switches: Vec<String>,
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaEndOfEpochTransaction {
    pub transactions: Vec<IotaEndOfEpochTransactionKind>,
}

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum IotaEndOfEpochTransactionKind {
    ChangeEpoch(IotaChangeEpoch),
    ChangeEpochV2(IotaChangeEpochV2),
    TransactionDenyRulesCreate,
}

#[serde_as]
#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "InputObjectKind")]
pub enum IotaInputObjectKind {
    // A Move package, must be immutable.
    MovePackage(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    // A Move object, either immutable, or owned mutable.
    ImmOrOwnedMoveObject(
        #[schemars(with = "ObjectRefSchema")]
        #[serde_as(as = "ObjectRefSchema")]
        ObjectReference,
    ),
    // A Move object that's shared and mutable.
    SharedMoveObject {
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        id: ObjectId,
        #[schemars(with = "SequenceNumberStringSchema")]
        #[serde_as(as = "SequenceNumberStringSchema")]
        initial_shared_version: Version,
        #[serde(default = "default_shared_object_mutability")]
        mutable: bool,
    },
}

/// A series of commands where the results of one command can be used in future
/// commands
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaProgrammableTransactionBlock {
    /// Input objects or primitive values
    pub inputs: Vec<IotaCallArg>,
    #[serde(rename = "transactions")]
    /// The transactions to be executed sequentially. A failure in any
    /// transaction will result in the failure of the entire programmable
    /// transaction block.
    pub commands: Vec<IotaCommand>,
}

impl Display for IotaProgrammableTransactionBlock {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self { inputs, commands } = self;
        writeln!(f, "Inputs: {inputs:?}")?;
        writeln!(f, "Commands: [")?;
        for c in commands {
            writeln!(f, "  {c},")?;
        }
        writeln!(f, "]")
    }
}

impl IotaProgrammableTransactionBlock {
    fn try_from_with_module_cache(
        value: ProgrammableTransaction,
        module_cache: &impl GetModule,
    ) -> Result<Self, anyhow::Error> {
        let ProgrammableTransaction { inputs, commands } = value;
        let input_types = Self::resolve_input_type(&inputs, &commands, module_cache);
        Ok(IotaProgrammableTransactionBlock {
            inputs: inputs
                .into_iter()
                .zip(input_types)
                .map(|(arg, layout)| IotaCallArg::try_from(arg, layout.as_ref()))
                .collect::<Result<_, _>>()?,
            commands: commands
                .into_iter()
                .map(IotaCommand::try_from)
                .collect::<Result<_, _>>()?,
        })
    }

    async fn try_from_with_package_resolver(
        value: ProgrammableTransaction,
        package_resolver: &Resolver<impl PackageStore>,
    ) -> Result<Self, anyhow::Error> {
        // If the pure input layouts cannot be built, we will use `None` for the input
        // types.
        let input_types = package_resolver
            .pure_input_layouts(&value)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("pure_input_layouts failed: {:?}", e);
                vec![None; value.inputs.len()]
            });

        let ProgrammableTransaction { inputs, commands } = value;
        Ok(IotaProgrammableTransactionBlock {
            inputs: inputs
                .into_iter()
                .zip(input_types)
                .map(|(arg, layout)| IotaCallArg::try_from(arg, layout.as_ref()))
                .collect::<Result<_, _>>()?,
            commands: commands
                .into_iter()
                .map(IotaCommand::try_from)
                .collect::<Result<_, _>>()?,
        })
    }

    fn resolve_input_type(
        inputs: &[CallArg],
        commands: &[Command],
        module_cache: &impl GetModule,
    ) -> Vec<Option<MoveTypeLayout>> {
        let mut result_types = vec![None; inputs.len()];
        for command in commands.iter() {
            match command {
                Command::MoveCall(cmd) => {
                    let module = identifier_sdk_to_core(&cmd.module);
                    let id = ModuleId::new(AccountAddress::new(cmd.package.into_bytes()), module);
                    let Some(types) = get_signature_types(id, &cmd.function, module_cache) else {
                        return result_types;
                    };
                    for (arg, type_) in cmd.arguments.iter().zip(types) {
                        if let (&Argument::Input(i), Some(type_)) = (arg, type_) {
                            if let Some(x) = result_types.get_mut(i as usize) {
                                x.replace(type_);
                            }
                        }
                    }
                }
                Command::SplitCoins(cmd) => {
                    for arg in &cmd.amounts {
                        if let &Argument::Input(i) = arg {
                            if let Some(x) = result_types.get_mut(i as usize) {
                                x.replace(MoveTypeLayout::U64);
                            }
                        }
                    }
                }
                Command::TransferObjects(TransferObjects {
                    address: Argument::Input(i),
                    ..
                }) => {
                    if let Some(x) = result_types.get_mut((*i) as usize) {
                        x.replace(MoveTypeLayout::Address);
                    }
                }
                _ => {}
            }
        }
        result_types
    }
}

fn get_signature_types(
    id: ModuleId,
    function: &Identifier,
    module_cache: &impl GetModule,
) -> Option<Vec<Option<MoveTypeLayout>>> {
    use std::borrow::Borrow;
    if let Ok(Some(module)) = module_cache.get_module_by_id(&id) {
        let module: &CompiledModule = module.borrow();
        let func = module
            .function_handles
            .iter()
            .find(|f| module.identifier_at(f.name).as_str() == function.as_str())?;
        Some(
            module
                .signature_at(func.parameters)
                .0
                .iter()
                .map(|s| primitive_type(module, &[], s))
                .collect(),
        )
    } else {
        None
    }
}

/// A single transaction in a programmable transaction block.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename = "IotaTransaction")]
pub enum IotaCommand {
    /// A call to either an entry or a public Move function
    MoveCall(Box<IotaProgrammableMoveCall>),
    /// `(Vec<forall T:key+store. T>, address)`
    /// It sends n-objects to the specified address. These objects must have
    /// store (public transfer) and either the previous owner must be an
    /// address or the object must be newly created.
    TransferObjects(Vec<IotaArgument>, IotaArgument),
    /// `(&mut Coin<T>, Vec<u64>)` -> `Vec<Coin<T>>`
    /// It splits off some amounts into a new coins with those amounts
    SplitCoins(IotaArgument, Vec<IotaArgument>),
    /// `(&mut Coin<T>, Vec<Coin<T>>)`
    /// It merges n-coins into the first coin
    MergeCoins(IotaArgument, Vec<IotaArgument>),
    /// Publishes a Move package. It takes the package bytes and a list of the
    /// package's transitive dependencies to link against on-chain.
    Publish(
        #[serde_as(as = "Vec<ObjectIdSchema>")]
        #[schemars(with = "Vec<ObjectIdSchema>")]
        Vec<ObjectId>,
    ),
    /// Upgrades a Move package
    Upgrade(
        #[serde_as(as = "Vec<ObjectIdSchema>")]
        #[schemars(with = "Vec<ObjectIdSchema>")]
        Vec<ObjectId>,
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
        IotaArgument,
    ),
    /// `forall T: Vec<T> -> vector<T>`
    /// Given n-values of the same type, it constructs a vector. For non objects
    /// or an empty vector, the type tag must be specified.
    MakeMoveVec(Option<String>, Vec<IotaArgument>),
}

impl Display for IotaCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MoveCall(p) => {
                write!(f, "MoveCall({p})")
            }
            Self::MakeMoveVec(ty_opt, elems) => {
                write!(f, "MakeMoveVec(")?;
                if let Some(ty) = ty_opt {
                    write!(f, "Some{ty}")?;
                } else {
                    write!(f, "None")?;
                }
                write!(f, ",[")?;
                write_sep(f, elems, None, ",")?;
                write!(f, "])")
            }
            Self::TransferObjects(objs, addr) => {
                write!(f, "TransferObjects([")?;
                write_sep(f, objs, None, ",")?;
                write!(f, "],{addr})")
            }
            Self::SplitCoins(coin, amounts) => {
                write!(f, "SplitCoins({coin},")?;
                write_sep(f, amounts, None, ",")?;
                write!(f, ")")
            }
            Self::MergeCoins(target, coins) => {
                write!(f, "MergeCoins({target},")?;
                write_sep(f, coins, None, ",")?;
                write!(f, ")")
            }
            Self::Publish(deps) => {
                write!(f, "Publish(<modules>,")?;
                write_sep(f, deps, None, ",")?;
                write!(f, ")")
            }
            Self::Upgrade(deps, current_package_id, ticket) => {
                write!(f, "Upgrade(<modules>, {ticket},")?;
                write_sep(f, deps, None, ",")?;
                write!(f, ", {current_package_id}")?;
                write!(f, ")")
            }
        }
    }
}

impl TryFrom<Command> for IotaCommand {
    type Error = anyhow::Error;

    fn try_from(value: Command) -> Result<Self, Self::Error> {
        Ok(match value {
            Command::MoveCall(cmd) => IotaCommand::MoveCall(Box::new(cmd.try_into()?)),
            Command::TransferObjects(cmd) => IotaCommand::TransferObjects(
                cmd.objects
                    .into_iter()
                    .map(IotaArgument::try_from)
                    .collect::<Result<_, _>>()?,
                cmd.address.try_into()?,
            ),
            Command::SplitCoins(cmd) => IotaCommand::SplitCoins(
                cmd.coin.try_into()?,
                cmd.amounts
                    .into_iter()
                    .map(IotaArgument::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            Command::MergeCoins(cmd) => IotaCommand::MergeCoins(
                cmd.coin.try_into()?,
                cmd.coins_to_merge
                    .into_iter()
                    .map(IotaArgument::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            Command::Publish(cmd) => IotaCommand::Publish(cmd.dependencies),
            Command::MakeMoveVector(cmd) => IotaCommand::MakeMoveVec(
                cmd.type_tag.map(|tag| tag.to_string()),
                cmd.elements
                    .into_iter()
                    .map(IotaArgument::try_from)
                    .collect::<Result<_, _>>()?,
            ),
            Command::Upgrade(cmd) => IotaCommand::Upgrade(
                cmd.dependencies,
                cmd.package,
                IotaArgument::try_from(cmd.ticket)?,
            ),
            _ => anyhow::bail!("unknown Command variant"),
        })
    }
}

/// An argument to a transaction in a programmable transaction block
#[derive(Debug, Copy, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum IotaArgument {
    /// The gas coin. The gas coin can only be used by-ref, except for with
    /// `TransferObjects`, which can use it by-value.
    GasCoin,
    /// One of the input objects or primitive values (from
    /// `ProgrammableTransactionBlock` inputs)
    Input(u16),
    /// The result of another transaction (from `ProgrammableTransactionBlock`
    /// transactions)
    Result(u16),
    /// Like a `Result` but it accesses a nested result. Currently, the only
    /// usage of this is to access a value from a Move call with multiple
    /// return values.
    NestedResult(u16, u16),
}

impl Display for IotaArgument {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GasCoin => write!(f, "GasCoin"),
            Self::Input(i) => write!(f, "Input({i})"),
            Self::Result(i) => write!(f, "Result({i})"),
            Self::NestedResult(i, j) => write!(f, "NestedResult({i},{j})"),
        }
    }
}

impl TryFrom<Argument> for IotaArgument {
    type Error = anyhow::Error;

    fn try_from(value: Argument) -> Result<Self, Self::Error> {
        Ok(match value {
            Argument::Gas => Self::GasCoin,
            Argument::Input(i) => Self::Input(i),
            Argument::Result(i) => Self::Result(i),
            Argument::NestedResult(i, j) => Self::NestedResult(i, j),
            _ => anyhow::bail!("unknown Argument variant"),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum PtbInput {
    PtbRef(IotaArgument),
    CallArg(IotaJsonValue),
}

/// The transaction for calling a Move function, either an entry function or a
/// public function (which cannot return references).
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IotaProgrammableMoveCall {
    /// The package containing the module and function.
    #[serde_as(as = "ObjectIdSchema")]
    #[schemars(with = "ObjectIdSchema")]
    pub package: ObjectId,
    /// The specific module in the package containing the function.
    pub module: String,
    /// The function to be called.
    pub function: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// The type arguments to the function.
    pub type_arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// The arguments to the function.
    pub arguments: Vec<IotaArgument>,
}

/// Writes `items` to `f`, joined by `separator`.
///
/// When `delimiters` is given the output is wrapped in them. An empty iterator
/// writes nothing at all, delimiters included.
pub(crate) fn write_sep<T: Display>(
    f: &mut Formatter<'_>,
    items: impl IntoIterator<Item = T>,
    delimiters: Option<(&str, &str)>,
    separator: &str,
) -> std::fmt::Result {
    let mut xs = items.into_iter();
    let Some(x) = xs.next() else {
        return Ok(());
    };
    if let Some((left, _)) = delimiters {
        write!(f, "{left}")?;
    }
    write!(f, "{x}")?;
    for x in xs {
        write!(f, "{separator}{x}")?;
    }
    if let Some((_, right)) = delimiters {
        write!(f, "{right}")?;
    }
    Ok(())
}

impl Display for IotaProgrammableMoveCall {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            package,
            module,
            function,
            type_arguments,
            arguments,
        } = self;
        write!(f, "{package}::{module}::{function}")?;
        if !type_arguments.is_empty() {
            write!(f, "<")?;
            write_sep(f, type_arguments, None, ",")?;
            write!(f, ">")?;
        }
        write!(f, "(")?;
        write_sep(f, arguments, None, ",")?;
        write!(f, ")")
    }
}

impl TryFrom<MoveCall> for IotaProgrammableMoveCall {
    type Error = anyhow::Error;

    fn try_from(value: MoveCall) -> Result<Self, Self::Error> {
        let MoveCall {
            package,
            module,
            function,
            type_arguments,
            arguments,
        } = value;
        Ok(Self {
            package,
            module: module.to_string(),
            function: function.to_string(),
            type_arguments: type_arguments.into_iter().map(|t| t.to_string()).collect(),
            arguments: arguments
                .into_iter()
                .map(IotaArgument::try_from)
                .collect::<Result<_, _>>()?,
        })
    }
}

const fn default_shared_object_mutability() -> bool {
    true
}

impl From<InputObjectKind> for IotaInputObjectKind {
    fn from(input: InputObjectKind) -> Self {
        match input {
            InputObjectKind::MovePackage(id) => Self::MovePackage(id),
            InputObjectKind::ImmOrOwnedMoveObject(oref) => Self::ImmOrOwnedMoveObject(oref),
            InputObjectKind::SharedMoveObject {
                id,
                initial_shared_version,
                mutable,
            } => Self::SharedMoveObject {
                id,
                initial_shared_version,
                mutable,
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename = "TypeTag", rename_all = "camelCase")]
pub struct IotaTypeTag(String);

impl IotaTypeTag {
    pub fn new(tag: String) -> Self {
        Self(tag)
    }
}

impl AsRef<str> for IotaTypeTag {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<IotaTypeTag> for TypeTag {
    type Error = anyhow::Error;
    fn try_from(tag: IotaTypeTag) -> Result<Self, Self::Error> {
        parse_iota_type_tag(&tag.0)
    }
}

impl From<TypeTag> for IotaTypeTag {
    fn from(tag: TypeTag) -> Self {
        Self(format!("{tag}"))
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RPCTransactionRequestParams {
    TransferObjectRequestParams(TransferObjectParams),
    MoveCallRequestParams(MoveCallParams),
}

#[serde_as]
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransferObjectParams {
    #[serde_as(as = "AddressSchema")]
    #[schemars(with = "AddressSchema")]
    pub recipient: Address,
    #[serde_as(as = "ObjectIdSchema")]
    #[schemars(with = "ObjectIdSchema")]
    pub object_id: ObjectId,
}

#[serde_as]
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MoveCallParams {
    #[serde_as(as = "ObjectIdSchema")]
    #[schemars(with = "ObjectIdSchema")]
    pub package_object_id: ObjectId,
    pub module: String,
    pub function: String,
    #[serde(default)]
    #[schemars(with = "Vec<TypeTagSchema>")]
    pub type_arguments: Vec<IotaTypeTag>,
    pub arguments: Vec<PtbInput>,
}

#[serde_as]
#[derive(Serialize, Deserialize, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransactionBlockBytes {
    /// BCS serialized transaction data bytes without its type tag, as base-64
    /// encoded string.
    #[schemars(with = "Base64Schema")]
    pub tx_bytes: Base64,
    /// the gas objects to be used
    #[schemars(with = "Vec<ObjectRefSchema>")]
    #[serde_as(as = "Vec<ObjectRefSchema>")]
    pub gas: Vec<ObjectReference>,
    /// objects to be used in this transaction
    pub input_objects: Vec<IotaInputObjectKind>,
}

impl TransactionBlockBytes {
    pub fn from_data(tx: Transaction) -> Result<Self, anyhow::Error> {
        Ok(Self {
            tx_bytes: Base64::from_bytes(&tx.to_bcs()),
            gas: tx.gas().to_vec(),
            input_objects: tx
                .input_objects()?
                .into_iter()
                .map(IotaInputObjectKind::from)
                .collect(),
        })
    }

    pub fn to_data(self) -> Result<Transaction, anyhow::Error> {
        bcs::from_bytes::<Transaction>(&self.tx_bytes.to_vec().map_err(|e| anyhow::anyhow!(e))?)
            .map_err(|e| anyhow::anyhow!(e))
    }
}

#[serde_as]
#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "OwnedObjectRef")]
pub struct OwnedObjectRef {
    #[schemars(with = "OwnerSchema")]
    #[serde_as(as = "OwnerSchema")]
    pub owner: Owner,
    #[schemars(with = "ObjectRefSchema")]
    #[serde_as(as = "ObjectRefSchema")]
    pub reference: ObjectReference,
}

impl OwnedObjectRef {
    pub fn object_id(&self) -> ObjectId {
        self.reference.object_id
    }
    pub fn version(&self) -> Version {
        self.reference.version
    }
}

#[serde_as]
#[derive(Eq, PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum IotaCallArg {
    // Needs to become an Object Ref or Object ID, depending on object type
    Object(IotaObjectArg),
    // pure value, bcs encoded
    Pure(IotaPureValue),
    /// The transaction this transaction depends on: it executes after that
    /// transaction, and fails if that transaction failed. Not usable by a command.
    TransactionDependency {
        #[serde_as(as = "Base58Schema")]
        #[schemars(with = "Base58Schema")]
        digest: TransactionDigest,
    },
}

impl IotaCallArg {
    pub fn try_from(
        value: CallArg,
        layout: Option<&MoveTypeLayout>,
    ) -> Result<Self, anyhow::Error> {
        Ok(match value {
            CallArg::Pure(p) => IotaCallArg::Pure(IotaPureValue {
                value_type: layout.map(|l| type_tag_core_to_sdk(&l.into())),
                value: IotaJsonValue::from_bcs_bytes(layout, &p)?,
            }),
            CallArg::ImmutableOrOwned(object_ref) => {
                IotaCallArg::Object(IotaObjectArg::ImmOrOwnedObject {
                    object_id: object_ref.object_id,
                    version: object_ref.version,
                    digest: object_ref.digest,
                })
            }
            CallArg::Shared(SharedObjectReference {
                object_id: id,
                initial_shared_version,
                mutable,
            }) => IotaCallArg::Object(IotaObjectArg::SharedObject {
                object_id: id,
                initial_shared_version,
                mutable,
            }),
            CallArg::Receiving(object_ref) => IotaCallArg::Object(IotaObjectArg::Receiving {
                object_id: object_ref.object_id,
                version: object_ref.version,
                digest: object_ref.digest,
            }),
            CallArg::TransactionDependency(digest) => IotaCallArg::TransactionDependency { digest },
            _ => anyhow::bail!("unknown CallArg variant"),
        })
    }

    pub fn pure(&self) -> Option<&IotaJsonValue> {
        match self {
            IotaCallArg::Pure(v) => Some(&v.value),
            _ => None,
        }
    }

    pub fn object(&self) -> Option<&ObjectId> {
        match self {
            IotaCallArg::Object(IotaObjectArg::SharedObject { object_id, .. })
            | IotaCallArg::Object(IotaObjectArg::ImmOrOwnedObject { object_id, .. })
            | IotaCallArg::Object(IotaObjectArg::Receiving { object_id, .. }) => Some(object_id),
            _ => None,
        }
    }
}

#[serde_as]
#[derive(Eq, PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IotaPureValue {
    #[schemars(with = "Option<TypeTagSchema>")]
    #[serde_as(as = "Option<TypeTagSchema>")]
    value_type: Option<TypeTag>,
    value: IotaJsonValue,
}

impl IotaPureValue {
    pub fn value(&self) -> IotaJsonValue {
        self.value.clone()
    }

    pub fn value_type(&self) -> Option<TypeTag> {
        self.value_type.clone()
    }
}

#[serde_as]
#[derive(Eq, PartialEq, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "objectType", rename_all = "camelCase")]
pub enum IotaObjectArg {
    // A Move object, either immutable, or owned mutable.
    #[serde(rename_all = "camelCase")]
    ImmOrOwnedObject {
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        object_id: ObjectId,
        #[schemars(with = "SequenceNumberStringSchema")]
        #[serde_as(as = "SequenceNumberStringSchema")]
        version: Version,
        #[serde_as(as = "Base58Schema")]
        #[schemars(with = "Base58Schema")]
        digest: ObjectDigest,
    },
    // A Move object that's shared.
    // SharedObject::mutable controls whether caller asks for a mutable reference to shared
    // object.
    #[serde(rename_all = "camelCase")]
    SharedObject {
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        object_id: ObjectId,
        #[schemars(with = "SequenceNumberStringSchema")]
        #[serde_as(as = "SequenceNumberStringSchema")]
        initial_shared_version: Version,
        mutable: bool,
    },
    // A reference to a Move object that's going to be received in the transaction.
    #[serde(rename_all = "camelCase")]
    Receiving {
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        object_id: ObjectId,
        #[schemars(with = "SequenceNumberStringSchema")]
        #[serde_as(as = "SequenceNumberStringSchema")]
        version: Version,
        #[serde_as(as = "Base58Schema")]
        #[schemars(with = "Base58Schema")]
        digest: ObjectDigest,
    },
}

#[serde_as]
#[derive(Clone, Debug, JsonSchema, Serialize, Deserialize)]
pub enum TransactionFilter {
    /// Query by checkpoint.
    Checkpoint(
        #[schemars(with = "String")]
        #[serde_as(as = "DisplayFromStr")]
        CheckpointSequenceNumber,
    ),
    /// Query by move function.
    MoveFunction {
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        package: ObjectId,
        module: Option<String>,
        function: Option<String>,
    },
    /// Query by input object.
    InputObject(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    /// Query by changed object, including created, mutated and unwrapped
    /// objects.
    ChangedObject(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    /// Query by sender address.
    FromAddress(
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        Address,
    ),
    /// Query by recipient address.
    ToAddress(
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        Address,
    ),
    /// Query by sender and recipient address.
    FromAndToAddress {
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        from: Address,
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        to: Address,
    },
    /// Query txs that have a given address as sender or recipient.
    FromOrToAddress {
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        addr: Address,
    },
    /// Query by transaction kind
    TransactionKind(IotaTransactionKind),
    /// Query transactions of any given kind in the input.
    TransactionKindIn(Vec<IotaTransactionKind>),
}

impl TransactionFilter {
    pub fn as_v2(&self) -> TransactionFilterV2 {
        match self {
            TransactionFilter::InputObject(o) => TransactionFilterV2::InputObject(*o),
            TransactionFilter::ChangedObject(o) => TransactionFilterV2::ChangedObject(*o),
            TransactionFilter::FromAddress(a) => TransactionFilterV2::FromAddress(*a),
            TransactionFilter::ToAddress(a) => TransactionFilterV2::ToAddress(*a),
            TransactionFilter::FromAndToAddress { from, to } => {
                TransactionFilterV2::FromAndToAddress {
                    from: *from,
                    to: *to,
                }
            }
            TransactionFilter::FromOrToAddress { addr } => {
                TransactionFilterV2::FromOrToAddress { addr: *addr }
            }
            TransactionFilter::MoveFunction {
                package,
                module,
                function,
            } => TransactionFilterV2::MoveFunction {
                package: *package,
                module: module.clone(),
                function: function.clone(),
            },
            TransactionFilter::TransactionKind(kind) => TransactionFilterV2::TransactionKind(*kind),
            TransactionFilter::TransactionKindIn(kinds) => {
                TransactionFilterV2::TransactionKindIn(kinds.clone())
            }
            TransactionFilter::Checkpoint(checkpoint) => {
                TransactionFilterV2::Checkpoint(*checkpoint)
            }
        }
    }
}

#[serde_as]
#[derive(Clone, Debug, JsonSchema, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TransactionFilterV2 {
    /// Query by checkpoint.
    Checkpoint(
        #[schemars(with = "String")]
        #[serde_as(as = "DisplayFromStr")]
        CheckpointSequenceNumber,
    ),
    /// Query by move function.
    MoveFunction {
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        package: ObjectId,
        module: Option<String>,
        function: Option<String>,
    },
    /// Query by input object.
    InputObject(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    /// Query by changed object, including created, mutated and unwrapped
    /// objects.
    ChangedObject(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    /// Query transactions that wrapped or deleted the specified object.
    /// Includes transactions that either created and immediately wrapped
    /// the object or unwrapped and immediately deleted it.
    WrappedOrDeletedObject(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    /// Query by sender address.
    FromAddress(
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        Address,
    ),
    /// Query by recipient address.
    ToAddress(
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        Address,
    ),
    /// Query by sender and recipient address.
    FromAndToAddress {
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        from: Address,
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        to: Address,
    },
    /// Query txs that have a given address as sender or recipient.
    FromOrToAddress {
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        addr: Address,
    },
    /// Query by transaction kind
    TransactionKind(IotaTransactionKind),
    /// Query transactions of any given kind in the input.
    TransactionKindIn(Vec<IotaTransactionKind>),
}

impl TransactionFilterV2 {
    pub fn as_v1(&self) -> Option<TransactionFilter> {
        match self {
            TransactionFilterV2::InputObject(o) => Some(TransactionFilter::InputObject(*o)),
            TransactionFilterV2::ChangedObject(o) => Some(TransactionFilter::ChangedObject(*o)),
            TransactionFilterV2::FromAddress(a) => Some(TransactionFilter::FromAddress(*a)),
            TransactionFilterV2::ToAddress(a) => Some(TransactionFilter::ToAddress(*a)),
            TransactionFilterV2::FromAndToAddress { from, to } => {
                Some(TransactionFilter::FromAndToAddress {
                    from: *from,
                    to: *to,
                })
            }
            TransactionFilterV2::FromOrToAddress { addr } => {
                Some(TransactionFilter::FromOrToAddress { addr: *addr })
            }
            TransactionFilterV2::MoveFunction {
                package,
                module,
                function,
            } => Some(TransactionFilter::MoveFunction {
                package: *package,
                module: module.clone(),
                function: function.clone(),
            }),
            TransactionFilterV2::TransactionKind(kind) => {
                Some(TransactionFilter::TransactionKind(*kind))
            }
            TransactionFilterV2::TransactionKindIn(kinds) => {
                Some(TransactionFilter::TransactionKindIn(kinds.clone()))
            }
            TransactionFilterV2::Checkpoint(checkpoint) => {
                Some(TransactionFilter::Checkpoint(*checkpoint))
            }
            // V2-only variants which do not have a V1 equivalent
            TransactionFilterV2::WrappedOrDeletedObject(_) => None,
        }
    }
}

/// Represents the type of a transaction. All transactions except
/// `ProgrammableTransaction` and `ClaimAccount` are considered system
/// transactions.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, EnumString, Display, Serialize, Deserialize, JsonSchema,
)]
#[non_exhaustive]
pub enum IotaTransactionKind {
    /// The `SystemTransaction` variant can be used to filter for all types of
    /// system transactions.
    SystemTransaction = 0,
    ProgrammableTransaction = 1,
    Genesis = 2,
    ConsensusCommitPrologueV1 = 3,
    RandomnessStateUpdate = 5,
    EndOfEpochTransaction = 6,
    TransactionDenyRulesUpdate = 7,
    ClaimAccount = 8,
}

impl IotaTransactionKind {
    /// The kinds that are not system transactions.
    pub const NON_SYSTEM_KINDS: [Self; 2] = [Self::ProgrammableTransaction, Self::ClaimAccount];

    /// Returns true if the transaction is a system transaction.
    pub fn is_system_transaction(&self) -> bool {
        !Self::NON_SYSTEM_KINDS.contains(self)
    }
}

impl TryFrom<&TransactionKind> for IotaTransactionKind {
    type Error = anyhow::Error;

    fn try_from(kind: &TransactionKind) -> Result<Self, Self::Error> {
        Ok(match kind {
            TransactionKind::Genesis(_) => Self::Genesis,
            TransactionKind::ConsensusCommitPrologueV1(_) => Self::ConsensusCommitPrologueV1,
            #[allow(deprecated)]
            TransactionKind::AuthenticatorStateUpdateV1Deprecated => Self::SystemTransaction,
            TransactionKind::RandomnessStateUpdate(_) => Self::RandomnessStateUpdate,
            TransactionKind::TransactionDenyRulesUpdate(_) => Self::TransactionDenyRulesUpdate,
            TransactionKind::EndOfEpoch(_) => Self::EndOfEpochTransaction,
            TransactionKind::Programmable(_) => Self::ProgrammableTransaction,
            TransactionKind::ClaimAccount(_) => Self::ClaimAccount,
            TransactionKind::TransactionDenyRulesUpdateV2(_) => Self::TransactionDenyRulesUpdate,
            _ => anyhow::bail!("unknown TransactionKind variant"),
        })
    }
}
