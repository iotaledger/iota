// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::RefCell,
    cmp::min,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use clap::*;
use iota_protocol_config_macros::{
    ProtocolConfigAccessors, ProtocolConfigFeatureFlagsGetters, ProtocolConfigOverride,
};
use move_vm_config::verifier::{MeterConfig, VerifierConfig};
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use tracing::{info, warn};

/// The minimum and maximum protocol versions supported by this build.
const MIN_PROTOCOL_VERSION: u64 = 1;
pub const MAX_PROTOCOL_VERSION: u64 = 44;

/// Protocol version that IIP8 took effect.
pub const PROTOCOL_VERSION_IIP8: u64 = 20;
// Record history of protocol version allocations here:
//
// Version 1:  Original version.
// Version 2:  Don't redistribute slashed staking rewards, fix computation of
//             SystemEpochInfoEventV1.
// Version 3:  Set the `relocate_event_module` to be true so that the module
//             that is associated as the "sending module" for an event is
//             relocated by linkage.
//             Add `Clock` based unlock to `Timelock` objects.
// Version 4:  Introduce the `max_type_to_layout_nodes` config that sets the
//             maximal nodes which are allowed when converting to a type layout.
// Version 5:  Introduce fixed protocol-defined base fee, IotaSystemStateV2 and
//             SystemEpochInfoEventV2.
//             Disallow adding new modules in `deps-only` packages.
//             Improve gas/wall time efficiency of some Move stdlib vector
//             functions.
//             Add new gas model version to update charging of functions.
//             Enable proper conversion of certain type argument errors in the
//             execution layer.
// Version 6:  Bound size of values created in the adapter.
// Version 7:  Improve handling of stake withdrawal from candidate validators.
// Version 8:  Variants as type nodes.
//             Enable smart ancestor selection for testnet.
//             Enable probing for accepted rounds in round prober for testnet.
//             Switch to distributed vote scoring in consensus in testnet.
//             Enable zstd compression for consensus tonic network in testnet.
//             Enable consensus garbage collection for testnet
//             Enable the new consensus commit rule for testnet.
//             Enable min_free_execution_slot for the shared object congestion
//             tracker in devnet.
// Version 9:  Disable smart ancestor selection for the testnet.
//             Enable zstd compression for consensus tonic network in mainnet.
//             Enable passkey auth in multisig for devnet.
//             Remove the iota-bridge from the framework.
// Version 10: Enable min_free_execution_slot for the shared object congestion
//             tracker in all networks.
//             Increase the committee size to 80 on all networks.
//             Enable round prober in consensus for mainnet.
//             Enable probing for accepted rounds in round prober for mainnet.
//             Switch to distributed vote scoring in consensus for mainnet.
//             Enable the new consensus commit rule for mainnet.
//             Enable consensus garbage collection for mainnet with GC depth set
//             to 60 rounds.
//             Enable batching in synchronizer for testnet
//             Enable the gas price feedback mechanism in devnet.
//             Enable Identifier input validation.
//             Removes unnecessary child object mutations
//             Add additional signature checks
//             Add additional linkage checks
// Version 11: Framework fix regarding candidate validator commission rate.
// Version 12: Enable the gas price feedback mechanism in all networks.
//             Enable the normalization of PTB arguments.
// Version 13: Introduce logic to allow the committee to be selected from a set
//             of eligible active validators.
//             Enable processing and tracking AuthorityCapabilitiesV1 from
//             non-committee validators in the devnet.
// Version 14: Switches the consensus protocol to Starfish in devnet.
//             Enable median-based commit timestamp calculation in consensus,
//             and enforce checkpoint timestamp monotonicity for testnet.
//             Enable batched block sync for mainnet.
//             Enable selecting committee only from active validators that
//             support the next epoch's version and issued valid
//             AuthorityCapabilities notification in testnet.
// Version 15: Enable shared object transaction bursts of 10 times average load
//             on devnet.
// Version 16: Enable selecting committee only from active validators that
//             support the next epoch's version and issued valid
//             AuthorityCapabilities notification.
//             Enable committing transactions only for traversed headers in
//             Starfish.
// Version 17: Increase the committee size to 100 on all networks.
// Version 18: Enable passkey authentication support in testnet.
// Version 19: Enable congestion limit overshoot in the gas price feedback
//             mechanism on devnet.
//             Enable a separate gas price feedback mechanism for transactions
//             using randomness on devnet.
//             Allow metadata bytes indexed with a dedicated key in compiled
//             Move modules in devnet.
//             Enable publishing package metadata v1 along with the package in
//             devnet.
//             Enable Move-based account authentication in devnet.
//             Increase the base cost for transfer receive object in devnet.
//             Switch consensus protocol to Starfish in testnet.
//             Enable passkey authentication support in mainnet.
//             Change epoch transaction will contain validator scores.
//             Enable validator scoring on testnet and enable adjustment of
//             validator rewards based on scores on Devnet.
// Version 20: Supports the calculation of validator scores while still passing
//             a default score value to the advance_epoch call. Enables this
//             decoupling on Testnet; Devnet and Mainnet behavior remain the
//             same.
//             Introduce Dynamic Minimum Commission (IIP-8) on all networks.
// Version 21: Enable overshoot of 100 in congestion control on testnet.
//             Enable congestion limit overshoot in the gas price feedback
//             mechanism on testnet.
//             Enable a separate gas price feedback mechanism for transactions
//             using randomness on testnet.
//             Enable fast commit syncer for faster recovery in devnet.
//             Add auth_context_tx native functions costs.
//             Reduce max_auth_gas in Devnet.
// Version 22: Enable overshoot of 100 in congestion control on all networks.
//             Enable congestion limit overshoot in the gas price feedback
//             mechanism on all networks.
//             Enable a separate gas price feedback mechanism for transactions
//             using randomness on all networks.
//             Enable Move-based account authentication in testnet.
//             Enable fast commit syncer for faster recovery on testnet.
// Version 23: Enable Move native context (TxContext via native functions) in
//             all networks. TxContext fields are read via native functions
//             instead of being deserialized from a BCS-encoded struct.
//             Enables sponsor, rgp, gas_price, and gas_budget to be exposed to
//             Move.
// Version 24: Switch consensus protocol to Starfish in all networks.
//             Enable Move-based sponsor account authentication in devnet.
//             Add AuthContext native functions cost for reading tx_data_bytes.
//             Enable additional borrow checks.
// Version 25: Deprecate zkLogin related parameters since zkLogin is no longer
//             supported.
// Version 26: Introduce a module to allow Move code to query protocol feature
//             flags at runtime.
// Version 27: Only sponsor Move authentication is performed pre-consensus in
//             devnet.
//             Enable consensus block restrictions on testnet and devnet:
//             bound block-header size to O(committee_size) and enable
//             garbage collection in the block manager.
// Version 28: Move authenticator contracts can now inspect which authenticator
//             function the sender and sponsor used during transaction execution
//             via new AuthContext accessors.
//             Enable Move-based account authentication in mainnet.
//             Enable Move-based sponsor account authentication in testnet.
// Version 29: Keep advancing the random beacon DKG state machine on every
//             commit while it is still pending -- regardless of whether new DKG
//             messages or confirmations arrived that commit -- so DKG resolves
//             from persisted state (completing, or failing once the timeout
//             round passes) even with no fresh inbound traffic, e.g. after a
//             validator restart. Without this it can stay pending forever and
//             block epoch close.
//             Enable median-based commit timestamp calculation in consensus,
//             and enforce checkpoint timestamp monotonicity for mainnet.
//             Enable fast commit syncer for faster recovery on all networks.
//             Enable consensus block restrictions on all networks:
//             bound block-header size to O(committee_size) and enable
//             garbage collection in the block manager.
// Version 30: Extend the protocol_config framework module with a generic
//             `get_attr<T>` native that lets Move code read any numeric or
//             boolean protocol parameter by name, returning T directly and
//             aborting on error.
//             Expose `is_feature_enabled` and `get_attr<T>` natives to the
//             iota_system package via a new iota_system::protocol_config
//             module.
// Version 31: Rebuild the framework binaries for the latest iota_system
//             validator set changes.
//             Enable validator metadata verification v2.
//             Amortize the minimum checkpoint interval over a sliding window
//             on non-Mainnet/Testnet chains.
//             Start publishing package metadata using module metadata as a
//             dynamic field.
//             Report a failure of the Move authentication with a distinct
//             `MoveAuthentication` execution error.
//             Enable the optimistic commit rule (StarfishSpeed) in Starfish
//             consensus on devnet.
// Version 32: Move validator count limits (min/max validator count) and
//             stake thresholds (joining stake, low/very low stake
//             thresholds, grace period) into the protocol config.
//             Enable the optimistic commit rule (StarfishSpeed) in Starfish
//             consensus on testnet.
//             Amortize the minimum checkpoint interval over a sliding window
//             on testnet.
//             Start publishing package metadata using module metadata as a
//             dynamic field on testnet.
//             Enable the redesigned leader schedule (sliding-window reputation
//             scoring and absolute-score bad-node selection) in Starfish
//             consensus on devnet.
//             Enable Move-based sponsor account authentication on mainnet.
//             Only sponsor Move authentication is performed pre-consensus on
//             mainnet.
//             Enable the P-COOL flow on devnet.
// Version 33: Amortize the minimum checkpoint interval over a sliding window
//             on mainnet.
//             Enable the sliding-window reputation scoring and absolute-score
//             bad-node selection on testnet
// Version 34: Bump the scorer version to 2 on devnet: misbehavior reports
//             carry a dedicated counter for invalid bundle parts, previously
//             folded into the unprovable block-fault counter.
//             Add the `iota::transaction_deny_rules` framework module and its
//             reserved object ID 0xDE9 (dormant until deny-rule governance
//             activates).
//             Stop locking immutable objects in post-consensus conflict
//             resolution.
//             Disable Move-based sponsor account authentication on mainnet.
// Version 35: Scale the PTB value size limit by the value's type.
//             Allow objects created or mutated by system transactions to exceed
//             the max object size limit.
//             Enable the optimistic commit rule (StarfishSpeed) in Starfish
//             consensus on mainnet.
//             Meter the packages a transaction publishes with the protocol
//             config's verifier limits in post-consensus validation, and set
//             those limits to the node config's defaults on all chains
//             (inert where the P-COOL flow is off).
//             Start publishing package metadata using module metadata as a
//             dynamic field on mainnet.
//             Enable the redesigned leader schedule (sliding-window reputation
//             scoring and absolute-score bad-node selection) in Starfish
//             consensus on mainnet.
// Version 36: Reject a transaction whose sender or sponsor is authenticated by
//             a `MoveAuthenticator` with an immutable account object.
// Version 37: Reject a transaction that names an object version in the range
//             assigned to canceled transactions, or one below it, from the
//             transaction bytes, before any object is loaded.
//             Reject `<SELF>` as an identifier in published modules.
//             Make the enum variant count limit explicit in the protocol
//             config.
//             Check the package that holds a `MoveAuthenticator`'s
//             authenticate function, and that package's dependencies, against
//             the package deny list.
//             Require the version field of a published module header to be the
//             encoding the serializer produces for that version, rejecting a
//             non-zero flavor byte below binary format version 7.
//             Reject the randomness state object as a `MoveAuthenticator`
//             input.
//             Traverse the module graph when checking a published module for
//             cyclic dependencies, instead of stopping at its immediate
//             dependencies.
// Version 38: Bound system Move packages by `max_move_system_package_size`
//             rather than the limit that applies to user packages.
//             Abort `iota::account::create_immutable_account_v1`, so no new
//             immutable account object can be created.
//             Validate PTB indices at signing time.
// Version 39: Allow random beacon DKG to complete after its timeout on devnet
//             and testnet.
//             The consensus handler's processed-transaction cache holds only
//             messages recorded as processed, so a cache hit gives the same
//             answer as the processed-message table on every validator. A
//             user transaction from an authority that has sent EndOfPublish
//             no longer makes a later transaction with the same key in the
//             same commit be skipped as a duplicate.
//             Raise the minimum validator joining stake to 6M IOTA, the low
//             stake threshold to 5.5M IOTA and the very low stake threshold to
//             5M IOTA on all chains.
//             Reject a multisig whose committee mixes Ed25519 with other key
//             schemes unless every committee member has signed.
//             Enable Groth16 verifying key input length checks before deserialization.
//             Reject the deprecated global storage instructions and non-empty
//             `acquires` lists when execution deserializes a module, and
//             verify modules without the acquires pass and with vector element
//             borrows checked by the call rule.
// Version 40: Post-consensus validation takes the instantiation-loop graph
//             edge limit, and whether the instantiation-loop check is
//             metered, from the protocol config.
//             Make the packages named by a `MoveAuthenticator`'s type
//             arguments inputs of that authenticator.
//             Limit the struct, enum and vector values in Move-call
//             arguments, per call and per transaction.
//             Reject `<SELF>` as an identifier in transactions, at signing,
//             after consensus and in block verification. Block verification
//             also rejects a block that carries a system transaction kind in
//             a user transaction or certificate.
//             Update the gas model version to 3.
//             Enable validator attestation on devnet, with the checkpoint
//             summary data version that certifies the verdicts.
// Version 41: Commit a block's transactions once its header is traversed even
//             if its acknowledgment quorum was reached first, outside Mainnet.
//             `ecdsa_r1::secp256r1_ecrecover` rejects a signature whose
//             restored x-coordinate is not below the field modulus.
//             Outside Mainnet and Testnet, a programmable transaction may
//             carry a transaction dependency input: its commands run only if
//             the named transaction succeeded in the current epoch. If that
//             transaction fails after the dependent was sequenced, the
//             dependent executes as failed with `TransactionDependencyFailed`.
//             Raise `max_auth_gas` to 0.001 IOTA on devnet.
//             Set the attestation freshness window on devnet.
//             Set the penalty for refuted attestations on devnet.
// Version 42: Enable built-in Move authenticators in devnet.
//             Enable creating SmartAccounts in devnet.
//             Introduce Move native functions for validating public keys for
//             Ed25519, Secp256k1, Secp256r1, and MultiSig signature schemes,
//             deriving IOTA addresses from public keys, and verifying a
//             signature of a personal message by a public key.
//             Introduce the Move native functions that return the nonce of the
//             transaction and the text a key holder signs to approve attaching
//             their key to a SmartAccount.
//             Set the gas costs of those natives and of the built-in Move
//             authenticators on all networks.
//             Add `tx_context::chain_identifier`, which returns the digest of
//             the genesis checkpoint, and set the gas cost of its native on
//             all networks.
//             Commit a block's transactions once its header is traversed even
//             if its acknowledgment quorum was reached first, on Mainnet.
//             Reject plain signatures for the addresses claims make explicit,
//             in devnet.
//             The signature check of the built-in Move authenticators charges,
//             besides its base cost, a cost per byte of the signature before
//             decoding it, and a cost per signature it carries, by scheme
//             (Ed25519, Secp256k1, Secp256r1, Passkey), before verifying them.
//             Bump the scorer version to 3 on devnet: it also counts rounds
//             without a committed header and scores at the EndOfPublish quorum.
//             A refuted attestation charges nobody in devnet and testnet,
//             also when the gas owner authorized the transaction.
//             Accept `ClaimAccount` transactions, with the bounds on a claim's
//             cost, in devnet.
//             Limit the total size of the child values a metered
//             transaction loads.
//             Make some additional bounds to binary tables explicit.
//             Reject secp256r1 public keys in the SEC1 compact encoding.
//             Enable the P-COOL flow and validator attestation in testnet,
//             with the penalty for refuted attestations, and adjust the
//             validator rewards by score there.
//             Raise `max_auth_gas` to 0.001 IOTA on testnet.
//             Post-consensus validation meters the packages an attested
//             transaction publishes, as it does for an unattested one, in
//             devnet and testnet.
//             Charge bcs::to_bytes for the size of its input.
// Version 43: Enable built-in Move authenticators in testnet.
//             Enable creating SmartAccounts in testnet.
//             Reject plain signatures for the addresses claims make explicit,
//             in testnet.
//             Accept `ClaimAccount` transactions, with the bounds on a claim's
//             cost, in testnet.
// Version 44: When the judge's re-run of a failed Move authentication passes,
//             the gas owner also pays for the re-run, and the checkpoint
//             certifies its units, in devnet and testnet.
//             Allow random beacon DKG to complete after its timeout on
//             mainnet.
//             Enable execution-worker congestion control on devnet with 24
//             execution workers. Randomness-using transactions there share
//             the suggested gas price calculator of all other transactions.
//             An address there is left unclaimed until the epoch ends once
//             10 claims of it failed.
#[derive(Copy, Clone, Debug, Hash, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProtocolVersion(u64);

impl ProtocolVersion {
    // The minimum and maximum protocol version supported by this binary.
    // Counterintuitively, this constant may change over time as support for old
    // protocol versions is removed from the source. This ensures that when a
    // new network (such as a testnet) is created, its genesis committee will
    // use a protocol version that is actually supported by the binary.
    pub const MIN: Self = Self(MIN_PROTOCOL_VERSION);

    pub const MAX: Self = Self(MAX_PROTOCOL_VERSION);

    #[cfg(not(msim))]
    const MAX_ALLOWED: Self = Self::MAX;

    // We create one additional "fake" version in simulator builds so that we can
    // test upgrades.
    #[cfg(msim)]
    pub const MAX_ALLOWED: Self = Self(MAX_PROTOCOL_VERSION + 1);

    pub fn new(v: u64) -> Self {
        Self(v)
    }

    pub const fn as_u64(&self) -> u64 {
        self.0
    }

    // For serde deserialization - we don't define a Default impl because there
    // isn't a single universally appropriate default value.
    pub fn max() -> Self {
        Self::MAX
    }
}

impl From<u64> for ProtocolVersion {
    fn from(v: u64) -> Self {
        Self::new(v)
    }
}

impl std::ops::Sub<u64> for ProtocolVersion {
    type Output = Self;
    fn sub(self, rhs: u64) -> Self::Output {
        Self::new(self.0 - rhs)
    }
}

impl std::ops::Add<u64> for ProtocolVersion {
    type Output = Self;
    fn add(self, rhs: u64) -> Self::Output {
        Self::new(self.0 + rhs)
    }
}

#[derive(
    Clone, Serialize, Deserialize, Debug, PartialEq, Copy, PartialOrd, Ord, Eq, ValueEnum, Default,
)]
pub enum Chain {
    Mainnet,
    Testnet,
    #[default]
    Unknown,
}

impl Chain {
    pub fn as_str(self) -> &'static str {
        match self {
            Chain::Mainnet => "mainnet",
            Chain::Testnet => "testnet",
            Chain::Unknown => "unknown",
        }
    }
}

pub struct Error(pub String);

// TODO: There are quite a few non boolean values in the feature flags. We
// should move them out.
/// Records on/off feature flags that may vary at each protocol version.
#[derive(
    Default,
    Clone,
    Serialize,
    Deserialize,
    Debug,
    ProtocolConfigFeatureFlagsGetters,
    ProtocolConfigOverride,
)]
struct FeatureFlags {
    // Add feature flags here, e.g.:
    // new_protocol_feature: bool,

    // Disables unnecessary invariant check in the Move VM when swapping the value out of a local
    // This flag is used to provide the correct MoveVM configuration for clients.
    #[serde(skip_serializing_if = "is_true")]
    disable_invariant_violation_check_in_swap_loc: bool,

    // If true, checks no extra bytes in a compiled module
    // This flag is used to provide the correct MoveVM configuration for clients.
    #[serde(skip_serializing_if = "is_true")]
    no_extraneous_module_bytes: bool,

    // How we order transactions coming out of consensus before sending to execution.
    #[serde(skip_serializing_if = "ConsensusTransactionOrdering::is_none")]
    consensus_transaction_ordering: ConsensusTransactionOrdering,

    // If true, use the hardened OTW check
    // This flag is used to provide the correct MoveVM configuration for clients.
    #[serde(skip_serializing_if = "is_true")]
    hardened_otw_check: bool,

    // Enable the poseidon hash function
    #[serde(skip_serializing_if = "is_false")]
    enable_poseidon: bool,

    // Enable native function for msm.
    #[serde(skip_serializing_if = "is_false")]
    enable_group_ops_native_function_msm: bool,

    // Controls the behavior of per object congestion control in consensus handler.
    #[serde(skip_serializing_if = "PerObjectCongestionControlMode::is_none")]
    per_object_congestion_control_mode: PerObjectCongestionControlMode,

    // The consensus protocol to be used for the epoch.
    #[serde(
        default = "ConsensusChoice::mysticeti_deprecated",
        skip_serializing_if = "ConsensusChoice::is_mysticeti_deprecated"
    )]
    consensus_choice: ConsensusChoice,

    // Consensus network to use.
    #[serde(skip_serializing_if = "ConsensusNetwork::is_tonic")]
    consensus_network: ConsensusNetwork,

    // Set the upper bound allowed for max_epoch in zklogin signature.
    #[deprecated]
    #[serde(skip_serializing_if = "Option::is_none")]
    zklogin_max_epoch_upper_bound_delta: Option<u64>,

    // Enable VDF
    #[serde(skip_serializing_if = "is_false")]
    enable_vdf: bool,

    // Enable passkey auth (SIP-9)
    #[serde(skip_serializing_if = "is_false")]
    passkey_auth: bool,

    // Rethrow type layout errors during serialization instead of trying to convert them.
    // This flag is used to provide the correct MoveVM configuration for clients.
    #[serde(skip_serializing_if = "is_true")]
    rethrow_serialization_type_layout_errors: bool,

    // Makes the event's sending module version-aware.
    #[serde(skip_serializing_if = "is_false")]
    relocate_event_module: bool,

    // Enable a protocol-defined base gas price for all transactions.
    #[serde(skip_serializing_if = "is_false")]
    protocol_defined_base_fee: bool,

    // Enable uncompressed group elements in BLS123-81 G1
    #[serde(skip_serializing_if = "is_false")]
    uncompressed_g1_group_elements: bool,

    // Disallow adding new modules in `deps-only` packages.
    #[serde(skip_serializing_if = "is_false")]
    disallow_new_modules_in_deps_only_packages: bool,

    // Enable v2 native charging for natives.
    #[serde(skip_serializing_if = "is_false")]
    native_charging_v2: bool,

    // Properly convert certain type argument errors in the execution layer.
    #[serde(skip_serializing_if = "is_false")]
    convert_type_argument_error: bool,

    // Probe rounds received by peers from every authority.
    #[serde(skip_serializing_if = "is_false")]
    consensus_round_prober: bool,

    // Use distributed vote leader scoring strategy in consensus.
    #[serde(skip_serializing_if = "is_false")]
    consensus_distributed_vote_scoring_strategy: bool,

    // Enables the new logic for collecting the subdag in the consensus linearizer. The new logic
    // does not stop the recursion at the highest committed round for each authority, but
    // allows to commit uncommitted blocks up to gc round (excluded) for that authority.
    #[serde(skip_serializing_if = "is_false")]
    consensus_linearize_subdag_v2: bool,

    // Variants count as nodes
    #[serde(skip_serializing_if = "is_false")]
    variant_nodes: bool,

    // Use smart ancestor selection in consensus.
    #[serde(skip_serializing_if = "is_false")]
    consensus_smart_ancestor_selection: bool,

    // Probe accepted rounds in round prober.
    #[serde(skip_serializing_if = "is_false")]
    consensus_round_prober_probe_accepted_rounds: bool,

    // If true, enable zstd compression for consensus tonic network.
    #[serde(skip_serializing_if = "is_false")]
    consensus_zstd_compression: bool,

    // Use the minimum free execution slot to schedule execution of a transaction in the shared
    // object congestion tracker.
    #[serde(skip_serializing_if = "is_false")]
    congestion_control_min_free_execution_slot: bool,

    // If true, multisig containing passkey sig is accepted.
    #[serde(skip_serializing_if = "is_false")]
    accept_passkey_in_multisig: bool,

    // If true, enabled batched block sync in consensus.
    #[serde(skip_serializing_if = "is_false")]
    consensus_batched_block_sync: bool,

    // To enable/disable the gas price feedback mechanism used for transactions
    // cancelled due to shared object congestion
    #[serde(skip_serializing_if = "is_false")]
    congestion_control_gas_price_feedback_mechanism: bool,

    // Validate identifier inputs separately
    #[serde(skip_serializing_if = "is_false")]
    validate_identifier_inputs: bool,

    // If true, enables the optimizations for child object mutations, removing unnecessary
    // mutations
    #[serde(skip_serializing_if = "is_false")]
    minimize_child_object_mutations: bool,

    // If true enable additional linkage checks.
    #[serde(skip_serializing_if = "is_false")]
    dependency_linkage_error: bool,

    // If true enable additional multisig checks.
    #[serde(skip_serializing_if = "is_false")]
    additional_multisig_checks: bool,

    // If true, enables the normalization of PTB arguments but does not yet enable splatting
    // `Result`s of length not equal to 1
    #[serde(skip_serializing_if = "is_false")]
    normalize_ptb_arguments: bool,

    // If true, use ChangeEpochV3 for epoch change to pass an additional eligible_active_validators
    // parameter to IotaSystem's advance_epoch call. This should only be enabled when on-chain
    // IotaSystem objects are updated as well.
    #[serde(skip_serializing_if = "is_false")]
    select_committee_from_eligible_validators: bool,

    // If true, non-committee active validators will sign and send AuthorityCapabilitiesV1 to the
    // committee. Once the committee reaches consensus over the AuthorityCapabilitiesV1, it is
    // recorded and possible to use in the committee selection if
    // select_validators_supporting_next_epoch_version is enabled. This flag does not change the
    // way that eligible_validators vector is created - still all active validators are used for
    // selecting the committee.
    #[serde(skip_serializing_if = "is_false")]
    track_non_committee_eligible_validators: bool,

    // The committee be selected from active_validators who support the next protocol version AND
    // have issued a correct AuthorityCapabilities notification. This flag should only be enabled
    // if both select_committee_from_eligible_validators and
    // track_non_committee_eligible_validators are enabled. If this is disabled, then all
    // active validators are used for selecting the committee (default behavior).
    #[serde(skip_serializing_if = "is_false")]
    select_committee_supporting_next_epoch_version: bool,

    // If true, then it (1) will not enforce monotonicity checks for a block's ancestors, (2)
    // calculates the commit's timestamp based on the weighted by stake median timestamp of the
    // leader's ancestors, and (3) enforces checkpoint timestamps are non-decreasing.
    #[serde(skip_serializing_if = "is_false")]
    consensus_median_timestamp_with_checkpoint_enforcement: bool,

    // If true, then transactions are committed only for traversed headers
    #[serde(skip_serializing_if = "is_false")]
    consensus_commit_transactions_only_for_traversed_headers: bool,

    // To enable/disable congestion limit overshoot in the gas price feedback mechanism.
    #[serde(skip_serializing_if = "is_false")]
    congestion_limit_overshoot_in_gas_price_feedback_mechanism: bool,

    // To enable/disable a separate gas price feedback mechanism for transactions using
    // randomness.
    #[serde(skip_serializing_if = "is_false")]
    separate_gas_price_feedback_mechanism_for_randomness: bool,

    // If true, it allows metadata bytes indexed with a dedicated key in a compiled module.
    // This flag is used to provide the correct MoveVM configuration for clients.
    #[serde(skip_serializing_if = "is_false")]
    metadata_in_module_bytes: bool,

    // If true, enables publishing package metadata v1 along with the package.
    #[serde(skip_serializing_if = "is_false")]
    publish_package_metadata: bool,

    // If true, enables the authentication of account using Move code.
    #[serde(skip_serializing_if = "is_false")]
    enable_move_authentication: bool,

    // If true, enables the authentication of a sponsor account using Move code.
    #[serde(skip_serializing_if = "is_false")]
    enable_move_authentication_for_sponsor: bool,

    // If true, the change epoch transaction will contain validator scores.
    #[serde(skip_serializing_if = "is_false")]
    pass_validator_scores_to_advance_epoch: bool,

    // If true, enables calculation of validator scores.
    #[serde(skip_serializing_if = "is_false")]
    calculate_validator_scores: bool,

    // If true, validators will use the committee's score to adjust rewards.
    #[serde(skip_serializing_if = "is_false")]
    adjust_rewards_by_score: bool,

    // If true, the change epoch transaction will contain the locally calculated validator scores.
    // If false, a default score (MAX_SCORE) is passed
    #[serde(skip_serializing_if = "is_false")]
    pass_calculated_validator_scores_to_advance_epoch: bool,

    // If true, enables the fast commit syncer in Starfish consensus for faster recovery
    // from large commit gaps. Also controls whether TransactionRef is used in commits
    // instead of BlockRef, and enables the associated gRPC endpoints for fetching
    // commits and transactions.
    #[serde(skip_serializing_if = "is_false")]
    consensus_fast_commit_sync: bool,

    // If true, enables consensus block restrictions: bounds the block header size for
    // a given committee size.
    #[serde(skip_serializing_if = "is_false")]
    consensus_block_restrictions: bool,

    // If true, enable `TxContext` Move API to go native.
    #[serde(skip_serializing_if = "is_false")]
    move_native_tx_context: bool,

    // If true, perform additional borrow checks
    #[serde(skip_serializing_if = "is_false")]
    additional_borrow_checks: bool,

    // If true, only sponsor Move authentication is performed pre-consensus.
    #[serde(skip_serializing_if = "is_false")]
    pre_consensus_sponsor_only_move_authentication: bool,

    // If true, enables the optimistic commit rule (StarfishSpeed) in Starfish consensus.
    #[serde(skip_serializing_if = "is_false")]
    consensus_starfish_speed: bool,

    // If true, keep advancing the random beacon DKG state machine on every
    // consensus commit while DKG is still pending, even when no new messages or
    // confirmations were processed that commit. This lets a validator resolve
    // DKG from already-persisted state (completing, or failing once the timeout
    // round passes) with no fresh inbound traffic -- e.g. after a restart --
    // instead of staying pending forever.
    #[serde(skip_serializing_if = "is_false")]
    always_advance_dkg_to_resolution: bool,

    // If true, enables the P-COOL (post-consensus owned-object locking) flow:
    // transactions bypass pre-consensus certification and owned-object locking,
    // and conflicts are resolved deterministically post-consensus (white-flag
    // conflict resolution) using persistent locks. Post-consensus deny checks
    // use a consensus-governed deny rule set instead of each validator's local
    // `TransactionDenyConfig`: validators announce proposed rules, and the
    // active set is their stake-weighted aggregate. The active set is mirrored
    // into the on-chain `TransactionDenyRules` object, which is created at the
    // end of the first epoch with the flow and updated by system transactions
    // when the active set changes.
    //
    // Post-consensus validation is deterministic: it reads object state as of
    // `pcool_deterministic_validation_horizon_distance` commits below the
    // commit it validates, and checks the sender against the coin deny list
    // for the coin types of its inputs there, with changes made this epoch
    // counting; execution no longer checks inputs against it. A committee
    // validator does not execute state-synced checkpoints while its epoch is
    // running: it waits for its own checkpoint builder and takes only
    // randomness signatures from state sync. Once the certified last
    // checkpoint of the epoch is known, it executes the rest of the epoch from
    // state sync and stops processing consensus commits.
    //
    // From protocol version 39 requires `max_meter_ticks_regex_reference_safety`,
    // `consensus_dedup_only_recorded_messages`, a positive
    // `pcool_deterministic_validation_horizon_distance` and
    // `deny_rule_update_max_entries_per_tx`, and excludes
    // `pre_consensus_sponsor_only_move_authentication`.
    #[serde(skip_serializing_if = "is_false")]
    enable_pcool_flow: bool,

    // No longer read: post-consensus validation never locks immutable inputs.
    // Kept because shipped protocol versions set it.
    #[serde(skip_serializing_if = "is_false")]
    pcool_skip_immutable_object_locks: bool,

    // No longer read: post-consensus validation always meters published
    // packages with the verifier limits from this config. Kept because
    // shipped protocol versions set it.
    #[serde(skip_serializing_if = "is_false")]
    pcool_verifier_limits_from_protocol_config: bool,

    // If true perform consistent verification of metadata
    #[serde(skip_serializing_if = "is_false")]
    validator_metadata_verify_v2: bool,

    // If true, the package holding a `MoveAuthenticator`'s authenticate function,
    // together with that package's dependencies, is checked against the package
    // deny list.
    #[serde(skip_serializing_if = "is_false")]
    deny_authenticator_packages: bool,

    // If true, package metadata can be published with ModuleMetadata as a dynamic
    // field.
    #[serde(skip_serializing_if = "is_false")]
    package_metadata_with_dynamic_module_metadata: bool,

    // If true, a failure of the Move authentication is reported with a distinct
    // `MoveAuthentication` execution error.
    #[serde(skip_serializing_if = "is_false")]
    report_move_authentication_error: bool,

    // If true, the Starfish leader schedule scores reputation over a sliding
    // window and rebuilds the swap table every `consensus_commits_per_schedule`
    // commits with a uniform base election; when false, V2 snapshot scoring +
    // stake-weighted base election is used.
    #[serde(skip_serializing_if = "is_false")]
    consensus_enable_sliding_window_leader_schedule: bool,

    // If true, Starfish selects "bad" leader-schedule nodes by absolute
    // normalized reputation score: exclude validators below a low threshold,
    // capped at a maximum number of validators, and keep a minimum-size good
    // (swap-in) pool; when false, the fixed stake cut by rank is used.
    #[serde(skip_serializing_if = "is_false")]
    consensus_enable_absolute_score_leader_schedule: bool,

    // If true, enables better errors and bounds for max ptb values
    #[serde(skip_serializing_if = "is_false")]
    max_ptb_value_size_v2: bool,

    // Allow objects created or mutated in system transactions to exceed the max object size limit.
    #[serde(skip_serializing_if = "is_false")]
    allow_unbounded_system_objects: bool,

    // If true, transaction validation rejects a `MoveAuthenticator` whose
    // account object is immutable.
    #[serde(skip_serializing_if = "is_false")]
    reject_immutable_account_objects: bool,

    // If true, `iota::account::create_immutable_account_v1` aborts, so no new
    // immutable account object can be created.
    #[serde(skip_serializing_if = "is_false")]
    reject_immutable_account_creation: bool,

    // If true, `validity_check` rejects a transaction that names an object
    // version at or above `Version::MAX_VALID_EXCL`, the range assigned to the
    // objects of canceled transactions, or right below it, from the transaction
    // bytes alone. Version assignment increments the largest input version and
    // halts the node when the result is not a valid version.
    #[serde(skip_serializing_if = "is_false")]
    validate_input_object_versions: bool,

    // Disallow self identifier
    #[serde(skip_serializing_if = "is_false")]
    disallow_self_identifier: bool,

    // Reject a transaction whose type arguments, Move call module or function
    // name, or Move authenticator type arguments carry an identifier that
    // move-core rejects (`<SELF>`), at signing, after consensus and in block
    // verification.
    #[serde(skip_serializing_if = "is_false")]
    disallow_self_identifier_in_transactions: bool,

    // If true, the version field of a published module header must be the encoding
    // the serializer produces for the version it decodes to. Below binary format
    // version 7 the flavor byte is not part of the header, and without this check
    // a non-zero flavor byte is masked off instead of rejected.
    #[serde(skip_serializing_if = "is_false")]
    check_canonical_module_version_header: bool,

    // If true, `validity_check` rejects a `MoveAuthenticator` that names the
    // randomness state object among its inputs. An authenticate function cannot
    // derive randomness from it, but naming it schedules the transaction as
    // randomness-using and defers it to a randomness round for nothing.
    #[serde(skip_serializing_if = "is_false")]
    disallow_randomness_in_move_authenticator: bool,

    // If true, the cyclic dependency check traverses the module graph. Without it
    // the traversal descends only into modules it has already visited, so it stops
    // at the immediate dependencies and never reports a cycle.
    #[serde(skip_serializing_if = "is_false")]
    check_cyclic_dependencies: bool,

    // Validate PTB input and result indices before signing.
    #[serde(skip_serializing_if = "is_false")]
    validate_ptb_argument_indices: bool,

    // If true, keep DKG pending after its timeout so that it can complete later
    // in the epoch.
    #[serde(skip_serializing_if = "is_false")]
    allow_dkg_completion_after_timeout: bool,

    // If true, a consensus message is skipped as a duplicate of an earlier message with the same
    // key that was recorded as processed or passed verification in the same commit:
    // - The consensus handler adds a message to its processed-transaction cache only after the
    //   epoch store recorded it as processed. Otherwise the cache also holds messages that were
    //   dropped without being recorded, and since it differs between validators and after a
    //   restart, skipping on a cache hit lets validators disagree about a later message with the
    //   same key.
    // - A user transaction from an authority that has sent EndOfPublish fails verification, so it
    //   does not make a later transaction with the same key in its commit be skipped.
    #[serde(skip_serializing_if = "is_false")]
    consensus_dedup_only_recorded_messages: bool,

    // If true, a multisig whose committee mixes Ed25519 with other key schemes
    // is only accepted when every committee member has signed. Ed25519 members
    // carry no flag byte in the multisig address preimage, so two different
    // mixed committees can derive the same address.
    #[serde(skip_serializing_if = "is_false")]
    reject_partially_signed_mixed_ed25519_multisig: bool,

    // If true, groth16::prepare_verifying_key checks that the verifying key has
    // no more than MAX_PUBLIC_INPUTS public inputs.
    #[serde(skip_serializing_if = "is_false")]
    limit_groth16_pvk_inputs: bool,

    // If true, groth16::verify_groth16_proof checks that the prepared verifying
    // key has the length implied by the number of public inputs, and aborts
    // with EInvalidVerifyingKey if it does not.
    #[serde(skip_serializing_if = "is_false")]
    check_groth16_pvk_length: bool,

    // If true, deprecate global storage ops everywhere. A module that uses the
    // deprecated global storage instructions, or has a non-empty `acquires`
    // list, fails to deserialize. The verifier skips the acquires pass, checks
    // vector element borrows with the same rule as calls, and fails if a
    // deprecated instruction reaches it. This applies to every module the VM
    // verifies, including published packages it loads. Signing always runs
    // with it on; post-consensus validation follows this flag.
    #[serde(skip_serializing_if = "is_false")]
    deprecate_global_storage_ops: bool,

    // If true, post-consensus validation meters the instantiation-loop check
    // of the bytecode verifier. Signing always meters it.
    #[serde(skip_serializing_if = "is_false")]
    meter_instantiation_loops: bool,

    // If true, the packages named by a `MoveAuthenticator`'s type arguments are
    // inputs of that authenticator, as those of a `MoveCall` are. Without it no
    // node waits for them, so a node that has not executed such a package's
    // publish yet fails an authentication that the others pass.
    #[serde(skip_serializing_if = "is_false")]
    move_authenticator_type_arg_packages_as_inputs: bool,

    // If true, the block-proposing validator attests each received user transaction
    // before sending it to consensus. The attestor certifies that Move authentication
    // passed and the attestation carries a computation cost estimate for
    // shared-object scheduling. The Move authenticators run at execution, and
    // in the attestor's dry run, then share at most `max_auth_gas`; the
    // transaction body gets the rest of the budget.
    #[serde(skip_serializing_if = "is_false")]
    enable_validator_attestation: bool,

    // If true, a block whose transactions reach their acknowledgment quorum
    // before its header is traversed is committed once its header is traversed.
    #[serde(skip_serializing_if = "is_false")]
    consensus_commit_transactions_once_traversed: bool,

    // If true, `ecdsa_r1::secp256r1_ecrecover` rejects a signature whose
    // restored x-coordinate `r + n` is not below the field modulus, instead
    // of wrapping it at 2^256.
    #[serde(skip_serializing_if = "is_false")]
    secp256r1_ecrecover_checks_x_below_p: bool,

    // If true, a programmable transaction may carry a transaction dependency
    // input. It executes after the named transaction, and fails without running
    // its commands if that transaction failed.
    #[serde(skip_serializing_if = "is_false")]
    enable_transaction_dependencies: bool,

    // If true, enables the authentication with built-in Move authenticators.
    #[serde(skip_serializing_if = "is_false")]
    enable_builtin_move_authenticators: bool,

    // If true, the `ClaimAccount` user transaction kind is accepted. It creates an
    // account object whose id is the sender's address, so a usable account also
    // requires `enable_builtin_move_authenticators`.
    #[serde(skip_serializing_if = "is_false")]
    enable_claim_account_transaction: bool,

    // If true, `smart_account::builder_v1` and a smart account `ClaimAccount` create a
    // `SmartAccount`; otherwise they abort.
    #[serde(skip_serializing_if = "is_false")]
    enable_smart_accounts: bool,

    // If true, post-consensus validation and admission reject a transaction in
    // which an address that a `ClaimAccount` made explicit signs with a plain
    // signature rather than a `MoveAuthenticator`. Once on, it stays on in every
    // later version, also if claims are turned off, so that a claimed address
    // never accepts plain signatures again.
    #[serde(skip_serializing_if = "is_false")]
    reject_plain_signatures_for_explicit_accounts: bool,

    // If true, the gas owner of an attested transaction pays for a failed Move
    // authentication only when the judge finds the account at fault, also when
    // the gas owner authorized the transaction. Otherwise such a gas owner
    // always pays, as it does for a cancellation or an invariant violation
    // whatever the flag. No effect without `enable_validator_attestation`.
    #[serde(skip_serializing_if = "is_false")]
    refuted_attestation_charges_nobody: bool,

    // If true, secp256r1 public keys in the SEC1 compact encoding (prefix
    // 0x05) are rejected in signatures and in `ecdsa_r1::secp256r1_verify`.
    #[serde(skip_serializing_if = "is_false")]
    secp256r1_strict_public_keys: bool,

    // If true, post-consensus validation meters the packages an attested
    // transaction publishes with the protocol config's verifier limits, as it
    // does for an unattested one. No effect without
    // `enable_validator_attestation`.
    #[serde(skip_serializing_if = "is_false")]
    meter_packages_of_attested_transactions: bool,

    // Rework type layout cache to version 2.
    #[serde(skip_serializing_if = "is_false")]
    type_layout_cache_v2: bool,

    // If true, a transaction cancelled at sequencing because it waited too
    // long for its transaction dependency is reported with a distinct
    // `ExecutionCanceledDueToPendingTransactionDependency` execution error.
    // Otherwise it is reported as congestion: of all its shared inputs, or of
    // the execution workers when it has none.
    #[serde(skip_serializing_if = "is_false")]
    report_pending_transaction_dependency_error: bool,

    // If true, when the Move authentication of an attested transaction fails
    // at execution and the judge's re-run at the recorded versions passes, the
    // gas owner pays for the re-run on top of execution's run, and the record
    // certifies the re-run's units for a node executing from a checkpoint.
    // Requires `refuted_attestation_charges_nobody`.
    #[serde(skip_serializing_if = "is_false")]
    charge_gas_owner_for_judge_rerun: bool,
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_false(b: &bool) -> bool {
    !b
}

/// Ordering mechanism for transactions in one consensus output.
#[derive(Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum ConsensusTransactionOrdering {
    /// No ordering. Transactions are processed in the order they appear in the
    /// consensus output.
    #[default]
    None,
    /// Order transactions by gas price, highest first.
    ByGasPrice,
}

impl ConsensusTransactionOrdering {
    pub fn is_none(&self) -> bool {
        matches!(self, ConsensusTransactionOrdering::None)
    }
}

// The config for per object congestion control in consensus handler.
#[derive(Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum PerObjectCongestionControlMode {
    #[default]
    None, // No congestion control.
    TotalGasBudget,        // Use txn gas budget as execution cost.
    TotalTxCount,          // Use total txn count as execution cost.
    TotalComputationUnits, // Use attested computation units as execution cost.
}

impl PerObjectCongestionControlMode {
    pub fn is_none(&self) -> bool {
        matches!(self, PerObjectCongestionControlMode::None)
    }
}

// Configuration options for consensus algorithm.
#[derive(Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum ConsensusChoice {
    /// Kept only so protocol-config serialization of historical epochs stays
    /// bit-for-bit identical; no runtime code branches on it.
    #[deprecated(note = "Mysticeti was replaced by Starfish")]
    MysticetiDeprecated,
    #[default]
    Starfish,
}

#[expect(deprecated)]
impl ConsensusChoice {
    /// serde deserialization default: an absent `consensus_choice` field in a
    /// historical snapshot deserializes to `MysticetiDeprecated` so that
    /// re-serialization stays byte-identical (the skip condition below also
    /// triggers on that variant). Decoupled from the Rust `Default` impl,
    /// which returns `Starfish` to reflect that Starfish is the current
    /// consensus protocol.
    fn mysticeti_deprecated() -> Self {
        ConsensusChoice::MysticetiDeprecated
    }

    pub fn is_mysticeti_deprecated(&self) -> bool {
        matches!(self, ConsensusChoice::MysticetiDeprecated)
    }
    pub fn is_starfish(&self) -> bool {
        matches!(self, ConsensusChoice::Starfish)
    }
}

// Configuration options for consensus network.
#[derive(Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum ConsensusNetwork {
    #[default]
    Tonic,
}

impl ConsensusNetwork {
    pub fn is_tonic(&self) -> bool {
        matches!(self, ConsensusNetwork::Tonic)
    }
}

/// Constants that change the behavior of the protocol.
///
/// The value of each constant here must be fixed for a given protocol version.
/// To change the value of a constant, advance the protocol version, and add
/// support for it in `get_for_version` under the new version number.
/// (below).
///
/// To add a new field to this struct, use the following procedure:
/// - Advance the protocol version.
/// - Add the field as a private `Option<T>` to the struct.
/// - Initialize the field to `None` in prior protocol versions.
/// - Initialize the field to `Some(val)` for your new protocol version.
/// - Add a public getter that simply unwraps the field.
/// - Two public getters of the form `field(&self) -> field_type` and `field_as_option(&self) ->
///   Option<field_type>` will be automatically generated for you.
/// Example for a field: `new_constant: Option<u64>`
/// ```rust,ignore
///      pub fn new_constant(&self) -> u64 {
///         self.new_constant.expect(Self::CONSTANT_ERR_MSG)
///     }
///      pub fn new_constant_as_option(&self) -> Option<u64> {
///         self.new_constant.expect(Self::CONSTANT_ERR_MSG)
///     }
/// ```
/// With `pub fn new_constant(&self) -> u64`, if the constant is accessed in a
/// protocol version in which it is not defined, the validator will crash.
/// (Crashing is necessary because this type of error would almost always result
/// in forking if not prevented here). If you don't want the validator to crash,
/// you can use the `pub fn new_constant_as_option(&self) -> Option<u64>`
/// getter, which will return `None` if the field is not defined at that
/// version.
/// - If you want a customized getter, you can add a method in the impl.
#[skip_serializing_none]
#[derive(Clone, Serialize, Debug, ProtocolConfigAccessors, ProtocolConfigOverride)]
pub struct ProtocolConfig {
    pub version: ProtocolVersion,

    feature_flags: FeatureFlags,

    // ==== Transaction input limits ====

    //
    /// Maximum serialized size of a transaction (in bytes).
    max_tx_size_bytes: Option<u64>,

    /// Maximum number of input objects to a transaction. Enforced by the
    /// transaction input checker. Pure inputs do not count towards it; all
    /// inputs together cannot exceed
    /// `iota_types::transaction::MAX_PROGRAMMABLE_TX_INPUTS`.
    max_input_objects: Option<u64>,

    /// Max size of objects a transaction can write to disk after completion.
    /// Enforce by the IOTA adapter. This is the sum of the serialized size
    /// of all objects written to disk. The max size of individual objects
    /// on the other hand is `max_move_object_size`.
    max_size_written_objects: Option<u64>,
    /// Max size of objects a system transaction can write to disk after
    /// completion. Enforce by the IOTA adapter. Similar to
    /// `max_size_written_objects` but for system transactions.
    max_size_written_objects_system_tx: Option<u64>,

    /// Maximum size of serialized transaction effects.
    max_serialized_tx_effects_size_bytes: Option<u64>,

    /// Maximum size of serialized transaction effects for system transactions.
    max_serialized_tx_effects_size_bytes_system_tx: Option<u64>,

    /// Maximum number of gas payment objects for a transaction.
    max_gas_payment_objects: Option<u32>,

    /// Maximum number of modules in a Publish transaction.
    max_modules_in_publish: Option<u32>,

    /// Maximum number of transitive dependencies in a package when publishing.
    max_package_dependencies: Option<u32>,

    /// Maximum number of arguments in a move call or a
    /// ProgrammableTransaction's TransferObjects command.
    max_arguments: Option<u32>,

    /// Maximum number of total type arguments, computed recursively.
    max_type_arguments: Option<u32>,

    /// Maximum depth of an individual type argument.
    max_type_argument_depth: Option<u32>,

    /// Maximum size of a Pure CallArg.
    max_pure_argument_size: Option<u32>,

    /// Maximum number of Commands in a ProgrammableTransaction.
    max_programmable_tx_commands: Option<u32>,

    // ==== Move VM, Move bytecode verifier, and execution limits ===

    //
    /// Maximum Move bytecode version the VM understands. All older versions are
    /// accepted.
    move_binary_format_version: Option<u32>,
    min_move_binary_format_version: Option<u32>,

    /// Configuration controlling binary tables size.
    binary_module_handles: Option<u16>,
    binary_struct_handles: Option<u16>,
    binary_function_handles: Option<u16>,
    binary_function_instantiations: Option<u16>,
    binary_signatures: Option<u16>,
    binary_constant_pool: Option<u16>,
    binary_identifiers: Option<u16>,
    binary_address_identifiers: Option<u16>,
    binary_struct_defs: Option<u16>,
    binary_struct_def_instantiations: Option<u16>,
    binary_function_defs: Option<u16>,
    binary_field_handles: Option<u16>,
    binary_field_instantiations: Option<u16>,
    binary_friend_decls: Option<u16>,
    binary_enum_defs: Option<u16>,
    binary_enum_def_instantiations: Option<u16>,
    binary_variant_handles: Option<u16>,
    binary_variant_instantiation_handles: Option<u16>,

    /// Maximum size of the `contents` part of an object, in bytes. Enforced by
    /// the IOTA adapter when effects are produced.
    max_move_object_size: Option<u64>,

    // TODO: Option<increase to 500 KB. currently, publishing a package > 500 KB exceeds the max
    // computation gas cost
    /// Maximum size of a Move package object, in bytes. Enforced by the IOTA
    /// adapter at the end of a publish transaction.
    max_move_package_size: Option<u64>,

    /// Max number of publish or upgrade commands allowed in a programmable
    /// transaction block.
    max_publish_or_upgrade_per_ptb: Option<u64>,

    /// Maximum gas budget in NANOS that a transaction can use.
    max_tx_gas: Option<u64>,

    /// Maximum gas budget in NANOS that a authentication transaction can use.
    max_auth_gas: Option<u64>,

    /// Maximum amount of the proposed gas price in NANOS (defined in the
    /// transaction).
    max_gas_price: Option<u64>,

    /// The max computation bucket for gas. This is the max that can be charged
    /// for computation.
    max_gas_computation_bucket: Option<u64>,

    // Define the value used to round up computation gas charges
    gas_rounding_step: Option<u64>,

    /// Maximum number of nested loops. Enforced by the Move bytecode verifier.
    max_loop_depth: Option<u64>,

    /// Maximum number of type arguments that can be bound to generic type
    /// parameters. Enforced by the Move bytecode verifier.
    max_generic_instantiation_length: Option<u64>,

    /// Maximum number of parameters that a Move function can have. Enforced by
    /// the Move bytecode verifier.
    max_function_parameters: Option<u64>,

    /// Maximum number of basic blocks that a Move function can have. Enforced
    /// by the Move bytecode verifier.
    max_basic_blocks: Option<u64>,

    /// Maximum stack size value. Enforced by the Move bytecode verifier.
    max_value_stack_size: Option<u64>,

    /// Maximum number of "type nodes", a metric for how big a SignatureToken
    /// will be when expanded into a fully qualified type. Enforced by the Move
    /// bytecode verifier.
    max_type_nodes: Option<u64>,

    /// Maximum number of push instructions in one function. Enforced by the
    /// Move bytecode verifier.
    max_push_size: Option<u64>,

    /// Maximum number of struct definitions in a module. Enforced by the Move
    /// bytecode verifier.
    max_struct_definitions: Option<u64>,

    /// Maximum number of function definitions in a module. Enforced by the Move
    /// bytecode verifier.
    max_function_definitions: Option<u64>,

    /// Maximum number of fields allowed in a struct definition. Enforced by the
    /// Move bytecode verifier.
    max_fields_in_struct: Option<u64>,

    /// Maximum dependency depth. Enforced by the Move linker when loading
    /// dependent modules.
    max_dependency_depth: Option<u64>,

    /// Maximum number of Move events that a single transaction can emit.
    /// Enforced by the VM during execution.
    max_num_event_emit: Option<u64>,

    /// Maximum number of new IDs that a single transaction can create. Enforced
    /// by the VM during execution.
    max_num_new_move_object_ids: Option<u64>,

    /// Maximum number of new IDs that a single system transaction can create.
    /// Enforced by the VM during execution.
    max_num_new_move_object_ids_system_tx: Option<u64>,

    /// Maximum number of IDs that a single transaction can delete. Enforced by
    /// the VM during execution.
    max_num_deleted_move_object_ids: Option<u64>,

    /// Maximum number of IDs that a single system transaction can delete.
    /// Enforced by the VM during execution.
    max_num_deleted_move_object_ids_system_tx: Option<u64>,

    /// Maximum number of IDs that a single transaction can transfer. Enforced
    /// by the VM during execution.
    max_num_transferred_move_object_ids: Option<u64>,

    /// Maximum number of IDs that a single system transaction can transfer.
    /// Enforced by the VM during execution.
    max_num_transferred_move_object_ids_system_tx: Option<u64>,

    /// Maximum size of a Move user event. Enforced by the VM during execution.
    max_event_emit_size: Option<u64>,

    /// Maximum size of a Move user event. Enforced by the VM during execution.
    max_event_emit_size_total: Option<u64>,

    /// Maximum length of a vector in Move. Enforced by the VM during execution,
    /// and for constants, by the verifier.
    max_move_vector_len: Option<u64>,

    /// Maximum length of an `Identifier` in Move. Enforced by the bytecode
    /// verifier at signing.
    max_move_identifier_len: Option<u64>,

    /// Maximum depth of a Move value within the VM.
    max_move_value_depth: Option<u64>,

    /// Maximum number of struct, enum and vector values in the arguments of
    /// one Move call.
    max_move_call_argument_nodes: Option<u64>,

    /// Maximum number of struct, enum and vector values in the arguments of
    /// all Move calls of one programmable transaction.
    max_move_call_argument_nodes_total: Option<u64>,

    /// Maximum number of variants in an enum. Enforced by the bytecode verifier
    /// at signing.
    max_move_enum_variants: Option<u64>,

    // === Metered bytecode verifier limits ===
    // Enforced on the packages a transaction publishes when post-consensus
    // validation checks them.
    // Signing, admission and simulation are validator-local decisions and use
    // each validator's own `VerifierSigningConfig` instead.

    //
    /// Maximum number of back edges in a Move function.
    max_back_edges_per_function: Option<u64>,

    /// Maximum number of back edges in a Move module.
    max_back_edges_per_module: Option<u64>,

    /// Maximum number of meter `ticks` spent verifying a Move function.
    max_verifier_meter_ticks_per_function: Option<u64>,

    /// Maximum number of meter `ticks` spent verifying a Move module.
    max_meter_ticks_per_module: Option<u64>,

    /// Maximum number of meter `ticks` spent verifying a Move package.
    max_meter_ticks_per_package: Option<u64>,

    /// Maximum number of meter `ticks` the regex-based reference safety check
    /// may spend per function, module and package. The check rejects a module
    /// it cannot finish within the limit.
    max_meter_ticks_regex_reference_safety: Option<u64>,

    /// Maximum number of edges in the instantiation-loop graph of a Move
    /// module, checked only by post-consensus validation. Signing uses a limit
    /// set in the binary instead, and execution does not check it.
    max_instantiation_loop_graph_edges: Option<u64>,

    // === Object runtime internal operation limits ====
    // These affect dynamic fields

    //
    /// Maximum number of cached objects in the object runtime ObjectStore.
    /// Enforced by object runtime during execution
    object_runtime_max_num_cached_objects: Option<u64>,

    /// Maximum number of cached objects in the object runtime ObjectStore in
    /// system transaction. Enforced by object runtime during execution
    object_runtime_max_num_cached_objects_system_tx: Option<u64>,

    /// Maximum number of stored objects accessed by object runtime ObjectStore.
    /// Enforced by object runtime during execution
    object_runtime_max_num_store_entries: Option<u64>,

    /// Maximum number of stored objects accessed by object runtime ObjectStore
    /// in system transaction. Enforced by object runtime during execution
    object_runtime_max_num_store_entries_system_tx: Option<u64>,

    // === Execution gas costs ====

    //
    /// Base cost for any IOTA transaction
    base_tx_cost_fixed: Option<u64>,

    /// Additional cost for a transaction that publishes a package
    /// i.e., the base cost of such a transaction is base_tx_cost_fixed +
    /// package_publish_cost_fixed
    package_publish_cost_fixed: Option<u64>,

    /// Cost per byte of a Move call transaction
    /// i.e., the cost of such a transaction is base_cost +
    /// (base_tx_cost_per_byte * size)
    base_tx_cost_per_byte: Option<u64>,

    /// Cost per byte for a transaction that publishes a package
    package_publish_cost_per_byte: Option<u64>,

    // Per-byte cost of reading an object during transaction execution
    obj_access_cost_read_per_byte: Option<u64>,

    // Per-byte cost of writing an object during transaction execution
    obj_access_cost_mutate_per_byte: Option<u64>,

    // Per-byte cost of deleting an object during transaction execution
    obj_access_cost_delete_per_byte: Option<u64>,

    /// Per-byte cost charged for each input object to a transaction.
    /// Meant to approximate the cost of checking locks for each object
    // TODO: Option<I'm not sure that this cost makes sense. Checking locks is "free"
    // in the sense that an invalid tx that can never be committed/pay gas can
    // force validators to check an arbitrary number of locks. If those checks are
    // "free" for invalid transactions, why charge for them in valid transactions
    // TODO: Option<if we keep this, I think we probably want it to be a fixed cost rather
    // than a per-byte cost. checking an object lock should not require loading an
    // entire object, just consulting an ID -> tx digest map
    obj_access_cost_verify_per_byte: Option<u64>,

    // Maximal nodes which are allowed when converting to a type layout.
    max_type_to_layout_nodes: Option<u64>,

    // Maximal size in bytes that a PTB value can be
    max_ptb_value_size: Option<u64>,

    // === Gas version. gas model ===

    //
    /// Gas model version, what code we are using to charge gas
    gas_model_version: Option<u64>,

    // === Storage gas costs ===

    //
    /// Per-byte cost of storing an object in the IOTA global object store. Some
    /// of this cost may be refundable if the object is later freed
    obj_data_cost_refundable: Option<u64>,

    // Per-byte cost of storing an object in the IOTA transaction log (e.g., in
    // CertifiedTransactionEffects) This depends on the size of various fields including the
    // effects TODO: Option<I don't fully understand this^ and more details would be useful
    obj_metadata_cost_non_refundable: Option<u64>,

    // === Tokenomics ===

    // TODO: Option<this should be changed to u64.
    /// Sender of a txn that touches an object will get this percent of the
    /// storage rebate back. In basis point.
    storage_rebate_rate: Option<u64>,

    /// The share of rewards that will be slashed and redistributed is 50%.
    /// In basis point.
    reward_slashing_rate: Option<u64>,

    /// Unit storage gas price, Nanos per internal gas unit.
    storage_gas_price: Option<u64>,

    // Base gas price for computation gas, nanos per computation unit.
    base_gas_price: Option<u64>,

    /// The number of tokens minted as a validator subsidy per epoch.
    validator_target_reward: Option<u64>,

    // === Core Protocol ===

    //
    /// Max number of transactions per checkpoint.
    /// Note that this is a protocol constant and not a config as validators
    /// must have this set to the same value, otherwise they *will* fork.
    max_transactions_per_checkpoint: Option<u64>,

    /// Max size of a checkpoint in bytes.
    /// Note that this is a protocol constant and not a config as validators
    /// must have this set to the same value, otherwise they *will* fork.
    max_checkpoint_size_bytes: Option<u64>,

    /// A protocol upgrade always requires 2f+1 stake to agree. We support a
    /// buffer of additional stake (as a fraction of f, expressed in basis
    /// points) that is required before an upgrade can happen automatically.
    /// 10000bps would indicate that complete unanimity is required (all
    /// 3f+1 must vote), while 0bps would indicate that 2f+1 is sufficient.
    buffer_stake_for_protocol_upgrade_bps: Option<u64>,

    // === Native Function Costs ===

    // `address` module
    // Cost params for the Move native function `address::from_bytes(bytes: vector<u8>)`
    address_from_bytes_cost_base: Option<u64>,
    // Cost params for the Move native function `address::to_u256(address): u256`
    address_to_u256_cost_base: Option<u64>,
    // Cost params for the Move native function `address::from_u256(u256): address`
    address_from_u256_cost_base: Option<u64>,

    // `config` module
    // Cost params for the Move native function `read_setting_impl<Name: copy + drop + store,
    // SettingValue: key + store, SettingDataValue: store, Value: copy + drop + store,
    // >(config: address, name: address, current_epoch: u64): Option<Value>`
    config_read_setting_impl_cost_base: Option<u64>,
    config_read_setting_impl_cost_per_byte: Option<u64>,

    // `dynamic_field` module
    // Cost params for the Move native function `hash_type_and_key<K: copy + drop + store>(parent:
    // address, k: K): address`
    dynamic_field_hash_type_and_key_cost_base: Option<u64>,
    dynamic_field_hash_type_and_key_type_cost_per_byte: Option<u64>,
    dynamic_field_hash_type_and_key_value_cost_per_byte: Option<u64>,
    dynamic_field_hash_type_and_key_type_tag_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `add_child_object<Child: key>(parent: address,
    // child: Child)`
    dynamic_field_add_child_object_cost_base: Option<u64>,
    dynamic_field_add_child_object_type_cost_per_byte: Option<u64>,
    dynamic_field_add_child_object_value_cost_per_byte: Option<u64>,
    dynamic_field_add_child_object_struct_tag_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `borrow_child_object_mut<Child: key>(parent: &mut
    // UID, id: address): &mut Child`
    dynamic_field_borrow_child_object_cost_base: Option<u64>,
    dynamic_field_borrow_child_object_child_ref_cost_per_byte: Option<u64>,
    dynamic_field_borrow_child_object_type_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `remove_child_object<Child: key>(parent: address,
    // id: address): Child`
    dynamic_field_remove_child_object_cost_base: Option<u64>,
    dynamic_field_remove_child_object_child_cost_per_byte: Option<u64>,
    dynamic_field_remove_child_object_type_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `has_child_object(parent: address, id: address):
    // bool`
    dynamic_field_has_child_object_cost_base: Option<u64>,
    // Cost params for the Move native function `has_child_object_with_ty<Child: key>(parent:
    // address, id: address): bool`
    dynamic_field_has_child_object_with_ty_cost_base: Option<u64>,
    dynamic_field_has_child_object_with_ty_type_cost_per_byte: Option<u64>,
    dynamic_field_has_child_object_with_ty_type_tag_cost_per_byte: Option<u64>,

    // `event` module
    // Cost params for the Move native function `event::emit<T: copy + drop>(event: T)`
    event_emit_cost_base: Option<u64>,
    event_emit_value_size_derivation_cost_per_byte: Option<u64>,
    event_emit_tag_size_derivation_cost_per_byte: Option<u64>,
    event_emit_output_cost_per_byte: Option<u64>,

    //  `object` module
    // Cost params for the Move native function `borrow_uid<T: key>(obj: &T): &UID`
    object_borrow_uid_cost_base: Option<u64>,
    // Cost params for the Move native function `delete_impl(id: address)`
    object_delete_impl_cost_base: Option<u64>,
    // Cost params for the Move native function `record_new_uid(id: address)`
    object_record_new_uid_cost_base: Option<u64>,

    // Transfer
    // Cost params for the Move native function `transfer_impl<T: key>(obj: T, recipient: address)`
    transfer_transfer_internal_cost_base: Option<u64>,
    // Cost params for the Move native function `freeze_object<T: key>(obj: T)`
    transfer_freeze_object_cost_base: Option<u64>,
    // Cost params for the Move native function `share_object<T: key>(obj: T)`
    transfer_share_object_cost_base: Option<u64>,
    // Cost params for the Move native function
    // `receive_object<T: key>(p: &mut UID, recv: Receiving<T>T)`
    transfer_receive_object_cost_base: Option<u64>,

    // TxContext
    // Cost params for the Move native function `transfer_impl<T: key>(obj: T, recipient: address)`
    tx_context_derive_id_cost_base: Option<u64>,
    tx_context_fresh_id_cost_base: Option<u64>,
    tx_context_sender_cost_base: Option<u64>,
    tx_context_digest_cost_base: Option<u64>,
    tx_context_epoch_cost_base: Option<u64>,
    tx_context_epoch_timestamp_ms_cost_base: Option<u64>,
    tx_context_sponsor_cost_base: Option<u64>,
    tx_context_rgp_cost_base: Option<u64>,
    tx_context_gas_price_cost_base: Option<u64>,
    tx_context_gas_budget_cost_base: Option<u64>,
    tx_context_ids_created_cost_base: Option<u64>,
    tx_context_replace_cost_base: Option<u64>,
    // Cost param for the Move native function `tx_context::native_tx_nonce(): vector<u8>`
    tx_context_tx_nonce_cost_base: Option<u64>,
    // Cost param for the Move native function
    // `smart_account_builtin_authenticator::key_proof_message(chain_identifier: vector<u8>,
    // account: address, new_account: bool, nonce: vector<u8>, valid_until_epoch: u64):
    // vector<u8>`
    smart_account_builtin_authenticator_key_proof_message_cost_base: Option<u64>,

    // Types
    // Cost params for the Move native function `is_one_time_witness<T: drop>(_: &T): bool`
    types_is_one_time_witness_cost_base: Option<u64>,
    types_is_one_time_witness_type_tag_cost_per_byte: Option<u64>,
    types_is_one_time_witness_type_cost_per_byte: Option<u64>,

    // Validator
    // Cost params for the Move native function `validate_metadata_bcs(metadata: vector<u8>)`
    validator_validate_metadata_cost_base: Option<u64>,
    validator_validate_metadata_data_cost_per_byte: Option<u64>,

    // Crypto natives
    crypto_invalid_arguments_cost: Option<u64>,
    // bls12381::bls12381_min_sig_verify
    bls12381_bls12381_min_sig_verify_cost_base: Option<u64>,
    bls12381_bls12381_min_sig_verify_msg_cost_per_byte: Option<u64>,
    bls12381_bls12381_min_sig_verify_msg_cost_per_block: Option<u64>,

    // bls12381::bls12381_min_pk_verify
    bls12381_bls12381_min_pk_verify_cost_base: Option<u64>,
    bls12381_bls12381_min_pk_verify_msg_cost_per_byte: Option<u64>,
    bls12381_bls12381_min_pk_verify_msg_cost_per_block: Option<u64>,

    // ecdsa_k1::ecrecover
    ecdsa_k1_ecrecover_keccak256_cost_base: Option<u64>,
    ecdsa_k1_ecrecover_keccak256_msg_cost_per_byte: Option<u64>,
    ecdsa_k1_ecrecover_keccak256_msg_cost_per_block: Option<u64>,
    ecdsa_k1_ecrecover_sha256_cost_base: Option<u64>,
    ecdsa_k1_ecrecover_sha256_msg_cost_per_byte: Option<u64>,
    ecdsa_k1_ecrecover_sha256_msg_cost_per_block: Option<u64>,

    // ecdsa_k1::decompress_pubkey
    ecdsa_k1_decompress_pubkey_cost_base: Option<u64>,

    // ecdsa_k1::secp256k1_verify
    ecdsa_k1_secp256k1_verify_keccak256_cost_base: Option<u64>,
    ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_byte: Option<u64>,
    ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_block: Option<u64>,
    ecdsa_k1_secp256k1_verify_sha256_cost_base: Option<u64>,
    ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_byte: Option<u64>,
    ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_block: Option<u64>,

    // ecdsa_r1::ecrecover
    ecdsa_r1_ecrecover_keccak256_cost_base: Option<u64>,
    ecdsa_r1_ecrecover_keccak256_msg_cost_per_byte: Option<u64>,
    ecdsa_r1_ecrecover_keccak256_msg_cost_per_block: Option<u64>,
    ecdsa_r1_ecrecover_sha256_cost_base: Option<u64>,
    ecdsa_r1_ecrecover_sha256_msg_cost_per_byte: Option<u64>,
    ecdsa_r1_ecrecover_sha256_msg_cost_per_block: Option<u64>,

    // ecdsa_r1::secp256k1_verify
    ecdsa_r1_secp256r1_verify_keccak256_cost_base: Option<u64>,
    ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_byte: Option<u64>,
    ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_block: Option<u64>,
    ecdsa_r1_secp256r1_verify_sha256_cost_base: Option<u64>,
    ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_byte: Option<u64>,
    ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_block: Option<u64>,

    // ecvrf::verify
    ecvrf_ecvrf_verify_cost_base: Option<u64>,
    ecvrf_ecvrf_verify_alpha_string_cost_per_byte: Option<u64>,
    ecvrf_ecvrf_verify_alpha_string_cost_per_block: Option<u64>,

    // ed25519
    ed25519_ed25519_verify_cost_base: Option<u64>,
    ed25519_ed25519_verify_msg_cost_per_byte: Option<u64>,
    ed25519_ed25519_verify_msg_cost_per_block: Option<u64>,

    // groth16::prepare_verifying_key
    groth16_prepare_verifying_key_bls12381_cost_base: Option<u64>,
    groth16_prepare_verifying_key_bn254_cost_base: Option<u64>,

    // groth16::verify_groth16_proof_internal
    groth16_verify_groth16_proof_internal_bls12381_cost_base: Option<u64>,
    groth16_verify_groth16_proof_internal_bls12381_cost_per_public_input: Option<u64>,
    groth16_verify_groth16_proof_internal_bn254_cost_base: Option<u64>,
    groth16_verify_groth16_proof_internal_bn254_cost_per_public_input: Option<u64>,
    groth16_verify_groth16_proof_internal_public_input_cost_per_byte: Option<u64>,

    // hash::blake2b256
    hash_blake2b256_cost_base: Option<u64>,
    hash_blake2b256_data_cost_per_byte: Option<u64>,
    hash_blake2b256_data_cost_per_block: Option<u64>,

    // hash::keccak256
    hash_keccak256_cost_base: Option<u64>,
    hash_keccak256_data_cost_per_byte: Option<u64>,
    hash_keccak256_data_cost_per_block: Option<u64>,

    // poseidon::poseidon_bn254
    poseidon_bn254_cost_base: Option<u64>,
    poseidon_bn254_cost_per_block: Option<u64>,

    // group_ops
    group_ops_bls12381_decode_scalar_cost: Option<u64>,
    group_ops_bls12381_decode_g1_cost: Option<u64>,
    group_ops_bls12381_decode_g2_cost: Option<u64>,
    group_ops_bls12381_decode_gt_cost: Option<u64>,
    group_ops_bls12381_scalar_add_cost: Option<u64>,
    group_ops_bls12381_g1_add_cost: Option<u64>,
    group_ops_bls12381_g2_add_cost: Option<u64>,
    group_ops_bls12381_gt_add_cost: Option<u64>,
    group_ops_bls12381_scalar_sub_cost: Option<u64>,
    group_ops_bls12381_g1_sub_cost: Option<u64>,
    group_ops_bls12381_g2_sub_cost: Option<u64>,
    group_ops_bls12381_gt_sub_cost: Option<u64>,
    group_ops_bls12381_scalar_mul_cost: Option<u64>,
    group_ops_bls12381_g1_mul_cost: Option<u64>,
    group_ops_bls12381_g2_mul_cost: Option<u64>,
    group_ops_bls12381_gt_mul_cost: Option<u64>,
    group_ops_bls12381_scalar_div_cost: Option<u64>,
    group_ops_bls12381_g1_div_cost: Option<u64>,
    group_ops_bls12381_g2_div_cost: Option<u64>,
    group_ops_bls12381_gt_div_cost: Option<u64>,
    group_ops_bls12381_g1_hash_to_base_cost: Option<u64>,
    group_ops_bls12381_g2_hash_to_base_cost: Option<u64>,
    group_ops_bls12381_g1_hash_to_cost_per_byte: Option<u64>,
    group_ops_bls12381_g2_hash_to_cost_per_byte: Option<u64>,
    group_ops_bls12381_g1_msm_base_cost: Option<u64>,
    group_ops_bls12381_g2_msm_base_cost: Option<u64>,
    group_ops_bls12381_g1_msm_base_cost_per_input: Option<u64>,
    group_ops_bls12381_g2_msm_base_cost_per_input: Option<u64>,
    group_ops_bls12381_msm_max_len: Option<u32>,
    group_ops_bls12381_pairing_cost: Option<u64>,
    group_ops_bls12381_g1_to_uncompressed_g1_cost: Option<u64>,
    group_ops_bls12381_uncompressed_g1_to_g1_cost: Option<u64>,
    group_ops_bls12381_uncompressed_g1_sum_base_cost: Option<u64>,
    group_ops_bls12381_uncompressed_g1_sum_cost_per_term: Option<u64>,
    group_ops_bls12381_uncompressed_g1_sum_max_terms: Option<u64>,

    // hmac::hmac_sha3_256
    hmac_hmac_sha3_256_cost_base: Option<u64>,
    hmac_hmac_sha3_256_input_cost_per_byte: Option<u64>,
    hmac_hmac_sha3_256_input_cost_per_block: Option<u64>,

    // zklogin::check_zklogin_id
    #[deprecated]
    check_zklogin_id_cost_base: Option<u64>,
    // zklogin::check_zklogin_issuer
    #[deprecated]
    check_zklogin_issuer_cost_base: Option<u64>,

    vdf_verify_vdf_cost: Option<u64>,
    vdf_hash_to_input_cost: Option<u64>,

    // Stdlib costs
    bcs_per_byte_serialized_cost: Option<u64>,
    bcs_legacy_min_output_size_cost: Option<u64>,
    bcs_failure_cost: Option<u64>,

    hash_sha2_256_base_cost: Option<u64>,
    hash_sha2_256_per_byte_cost: Option<u64>,
    hash_sha2_256_legacy_min_input_len_cost: Option<u64>,
    hash_sha3_256_base_cost: Option<u64>,
    hash_sha3_256_per_byte_cost: Option<u64>,
    hash_sha3_256_legacy_min_input_len_cost: Option<u64>,
    type_name_get_base_cost: Option<u64>,
    type_name_get_per_byte_cost: Option<u64>,

    string_check_utf8_base_cost: Option<u64>,
    string_check_utf8_per_byte_cost: Option<u64>,
    string_is_char_boundary_base_cost: Option<u64>,
    string_sub_string_base_cost: Option<u64>,
    string_sub_string_per_byte_cost: Option<u64>,
    string_index_of_base_cost: Option<u64>,
    string_index_of_per_byte_pattern_cost: Option<u64>,
    string_index_of_per_byte_searched_cost: Option<u64>,

    vector_empty_base_cost: Option<u64>,
    vector_length_base_cost: Option<u64>,
    vector_push_back_base_cost: Option<u64>,
    vector_push_back_legacy_per_abstract_memory_unit_cost: Option<u64>,
    vector_borrow_base_cost: Option<u64>,
    vector_pop_back_base_cost: Option<u64>,
    vector_destroy_empty_base_cost: Option<u64>,
    vector_swap_base_cost: Option<u64>,
    debug_print_base_cost: Option<u64>,
    debug_print_stack_trace_base_cost: Option<u64>,

    // === Execution Version ===
    execution_version: Option<u64>,

    // Dictates the threshold (percentage of stake) that is used to calculate the "bad" nodes to be
    // swapped when creating the consensus schedule. The values should be of the range [0 - 33].
    // Anything above 33 (f) will not be allowed.
    consensus_bad_nodes_stake_threshold: Option<u64>,

    #[deprecated]
    max_jwk_votes_per_validator_per_epoch: Option<u64>,
    // The maximum age of a JWK in epochs before it is removed from the AuthenticatorState object.
    // Applied at the end of an epoch as a delta from the new epoch value, so setting this to 1
    // will cause the new epoch to start with JWKs from the previous epoch still valid.
    #[deprecated]
    max_age_of_jwk_in_epochs: Option<u64>,

    // === random beacon ===
    /// Maximum allowed precision loss when reducing voting weights for the
    /// random beacon protocol.
    random_beacon_reduction_allowed_delta: Option<u16>,

    /// Minimum number of shares below which voting weights will not be reduced
    /// for the random beacon protocol.
    random_beacon_reduction_lower_bound: Option<u32>,

    /// Consensus Round after which DKG should be aborted and randomness
    /// disabled for the epoch, if it hasn't already completed.
    random_beacon_dkg_timeout_round: Option<u32>,

    /// Minimum interval between consecutive rounds of generated randomness.
    random_beacon_min_round_interval_ms: Option<u64>,

    /// Version of the random beacon DKG protocol.
    /// 0 was deprecated (and currently not supported), 1 is the default
    /// version.
    random_beacon_dkg_version: Option<u64>,

    /// The maximum serialized transaction size (in bytes) accepted by
    /// consensus. `consensus_max_transaction_size_bytes` should include
    /// space for additional metadata, on top of the `max_tx_size_bytes`
    /// value.
    consensus_max_transaction_size_bytes: Option<u64>,
    /// The maximum size of transactions included in a consensus block.
    consensus_max_transactions_in_block_bytes: Option<u64>,
    /// The maximum number of transactions included in a consensus block.
    consensus_max_num_transactions_in_block: Option<u64>,

    /// The max number of consensus rounds a transaction can be deferred due to
    /// shared object congestion. Transactions will be cancelled after this
    /// many rounds.
    max_deferral_rounds_for_congestion_control: Option<u64>,

    /// The max number of commits that generate randomness at which a
    /// transaction that uses randomness can be deferred before it is
    /// cancelled. It can be scheduled only in such a commit, so the rounds it
    /// waits for one do not count, nor do those it waits for DKG at the start
    /// of an epoch. While it waits, it keeps the suggested gas price an
    /// earlier deferral recorded.
    /// `None` applies `max_deferral_rounds_for_congestion_control` to it,
    /// counted in rounds from its first deferral, and a wait for randomness
    /// then drops the recorded price.
    max_deferral_rounds_for_congestion_control_for_randomness: Option<u64>,

    /// Minimum interval of commit timestamps between consecutive checkpoints.
    min_checkpoint_interval_ms: Option<u64>,

    /// Number of recent checkpoints over which `min_checkpoint_interval_ms`
    /// may be amortized. When set, a checkpoint is built once the full
    /// interval elapsed since the previous checkpoint, or once the checkpoint
    /// this many back in the current epoch is at least that many intervals
    /// older. The windowed arm recycles the slack that discrete commit
    /// timestamps add to the strict arm, holding the sustained rate at the
    /// ceiling, while the strict arm keeps quiet gaps within one interval.
    /// The window does not cross epoch boundaries; before it fills — and
    /// always when unset — only the strict adjacent check applies.
    checkpoint_rate_window_size: Option<u64>,

    /// Version number to use for version_specific_data in `CheckpointSummary`.
    /// 2 adds the attestation entries and totals and is required by
    /// `enable_validator_attestation`.
    checkpoint_summary_version_specific_data: Option<u64>,

    /// Tolerance, in percent of the executed computation units, within which
    /// an attestor's claimed units count as accurate. Both sides are rounded
    /// up to `gas_rounding_step` and capped at the budget on out-of-gas, and
    /// the check only applies when the transaction body ran. Unset disables
    /// it.
    attestor_accuracy_tolerance_percentage: Option<u64>,

    /// Sum of the squared wasted authentication units of an attestor's refuted
    /// attestations at which the cut takes its whole epoch reward, through its
    /// entry in the change-epoch scores: one fault of √value units takes it
    /// all, one of half that size a quarter; 0 takes the whole reward on the
    /// first refuted attestation. The cut reaches the reward only under
    /// `adjust_rewards_by_score`. An attestor whose sum reaches it has its
    /// attested transactions dropped at post-consensus validation for the rest
    /// of the epoch. Unset disables the penalty and the cutoff.
    attestation_max_refuted_units_squared: Option<u64>,

    /// How many commits before the one an attested transaction was first
    /// sequenced in a recorded version may have stopped being current for the
    /// judge to re-run authentication at it; leader rounds for a version a
    /// commit prologue or a deny-rules update superseded, the only position
    /// those carry. Unset admits any commit of the epoch.
    attestation_freshness_window_commits: Option<u64>,

    /// The max number of transactions that can be included in a single Soft
    /// Bundle.
    max_soft_bundle_size: Option<u64>,

    /// Deprecated because of bridge removal.
    /// Whether to try to form bridge committee
    // Note: this is not a feature flag because we want to distinguish between
    // `None` and `Some(false)`, as committee was already finalized on Testnet.
    bridge_should_try_to_finalize_committee: Option<bool>,

    /// The max accumulated txn execution cost per object in a mysticeti commit.
    /// Transactions in a commit will be deferred once their touch shared
    /// objects hit this limit. Note that if
    /// `max_congestion_limit_overshoot_per_commit` is set, this may be overshot
    /// within a single commit, but the limit will be enforced in the long run.
    max_accumulated_txn_cost_per_object_in_mysticeti_commit: Option<u64>,

    /// Maximum number of committee (validators taking part in consensus)
    /// validators at any moment. We do not allow the number of committee
    /// validators in any epoch to go above this.
    max_committee_members_count: Option<u64>,

    /// Maximum number of added plus removed entries one injected
    /// `TransactionDenyRulesUpdate` transaction may carry; a larger diff is
    /// split into multiple transactions in the same commit. Required by
    /// `enable_pcool_flow` from protocol version 39.
    deny_rule_update_max_entries_per_tx: Option<u64>,

    /// Configures the garbage collection depth for consensus. When is unset or
    /// `0` then the garbage collection is disabled.
    consensus_gc_depth: Option<u32>,

    /// Configures the maximum number of acknowledgments to be included in a
    /// block. It must be reasonably larger than the number of validators
    /// because not all validators create their blocks at the same pace.
    /// Default value set to 400. (5 x expected committee size (80)).
    /// Applicable only to `starfish` consensus.
    consensus_max_acknowledgments_per_block: Option<u32>,

    /// The maximum amount that is allowed to overshoot the congestion limit
    /// specified by 'max_accumulated_txn_cost_per_object_in_mysticeti_commit'
    /// for any single commit. Any overshoot is tracked as a debt that must
    /// be accounted for in subsequent commits.
    max_congestion_limit_overshoot_per_commit: Option<u64>,

    /// Maximum number of transactions from a single consensus commit that may
    /// be scheduled to execute concurrently (the execution-worker pool size).
    /// `Some` activates execution-worker congestion control, under which
    /// owned-object-only transactions are also scheduled, deferred and shed
    /// by the congestion tracker; `None` disables it.
    ///
    /// Must be positive. Requires `enable_pcool_flow`,
    /// `max_accumulated_txn_cost_per_object_in_mysticeti_commit`, a
    /// `per_object_congestion_control_mode` other than `None` and
    /// `congestion_control_gas_price_feedback_mechanism`, and excludes
    /// `separate_gas_price_feedback_mechanism_for_randomness`.
    ///
    /// Where it is set and `ClaimAccount` is accepted, the address of a
    /// cancelled claim can be claimed again in the same epoch, so such a
    /// version must also set `claim_account_max_failed_claims_per_address`.
    max_concurrent_execution_workers: Option<u16>,

    /// How many consensus commits back post-consensus validation reads object
    /// state. Validating a transaction in commit C reads object state as of
    /// commit C - K, where K is this distance; that commit is the horizon of
    /// C, and it must be fully executed before C is validated. Set on Devnet
    /// from protocol version 39. Required by `enable_pcool_flow` from that
    /// version.
    pcool_deterministic_validation_horizon_distance: Option<u64>,

    /// Scorer version. When set to `None`, MisbehaviorReports are not sent nor
    /// considered valid. When set to `Some(version)`, scores are included in
    /// the MisbehaviorReports messages, where `version` determines the scoring
    /// formulas and metrics to be used. Even if set to None, the Scorer
    /// component is created, having access to metrics and being able to expose
    /// validator scores. Also gates the wire format of the
    /// `MisbehaviorReport` consensus transaction: scorers 1 and 2 use reports
    /// of the same version, and scorer 3 uses version 2 reports. Scorer 3
    /// needs `consensus_absent_rounds_min_gap`.
    scorer_version: Option<u16>,

    /// Minimum number of rounds without a committed header of an authority for
    /// the gap to count in full as its absence when its next header is
    /// committed. The gap can include rounds in which the authority produced
    /// headers that were never committed. The value when an epoch's consensus
    /// stats are created holds for the whole epoch; with `None`, that epoch
    /// counts no absences.
    consensus_absent_rounds_min_gap: Option<u64>,

    // `auth_context` module
    // Cost params for the Move native function `native_digest(): vector<u8>`
    auth_context_digest_cost_base: Option<u64>,
    // Cost params for the Move native function `native_tx_data_bytes(): &vector<u8>`
    auth_context_tx_data_bytes_cost_base: Option<u64>,
    auth_context_tx_data_bytes_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `native_tx_commands<C>(): vector<C>`
    auth_context_tx_commands_cost_base: Option<u64>,
    auth_context_tx_commands_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `native_tx_inputs<I>(): vector<I>`
    auth_context_tx_inputs_cost_base: Option<u64>,
    auth_context_tx_inputs_cost_per_byte: Option<u64>,
    // Cost params for the Move native function `fun native_replace<I, C>(auth_digest: vector<u8>,
    // tx_inputs: vector<I>, tx_commands: vector<C>, tx_data_bytes: vector<u8>)`
    auth_context_replace_cost_base: Option<u64>,
    auth_context_replace_cost_per_byte: Option<u64>,
    // Cost params for the Move native functions
    // `fun native_sender_authenticator_function_info_v1<F>(): &Option<F>`
    // `fun native_sponsor_authenticator_function_info_v1<F>(): &Option<F>`
    auth_context_authenticator_function_info_v1_cost_base: Option<u64>,

    /// Number of committed subdags between leader-schedule recomputations.
    /// When unset, defaults to 300.
    consensus_commits_per_schedule: Option<u32>,

    /// Minimum number of active validators at any moment.
    /// Supersedes `SystemParametersV1::min_validator_count`.
    min_validator_count: Option<u64>,

    /// Maximum number of active validators at any moment. The number of
    /// validators in any epoch is not allowed to go above this.
    /// Supersedes `SystemParametersV1::max_validator_count`.
    max_validator_count: Option<u64>,

    /// Minimum stake, in nanos, a validator candidate needs to join the
    /// active set. Supersedes
    /// `SystemParametersV1::min_validator_joining_stake`.
    min_validator_joining_stake: Option<u64>,

    /// Active validators with stake, in nanos, below this threshold are
    /// considered at risk and are removed after
    /// `validator_low_stake_grace_period` consecutive epochs below it.
    /// Supersedes `SystemParametersV1::validator_low_stake_threshold`.
    validator_low_stake_threshold: Option<u64>,

    /// Active validators with stake, in nanos, below this threshold are
    /// removed at the next epoch boundary without a grace period.
    /// Supersedes `SystemParametersV1::validator_very_low_stake_threshold`.
    validator_very_low_stake_threshold: Option<u64>,

    /// Number of consecutive epochs a validator may stay below
    /// `validator_low_stake_threshold` before being removed.
    /// Supersedes `SystemParametersV1::validator_low_stake_grace_period`.
    validator_low_stake_grace_period: Option<u64>,

    /// Number of committed subdags the sliding-window leader scorer aggregates
    /// over (the scoring depth). When unset, defaults to 600. Must be at least
    /// `consensus_commits_per_schedule`.
    consensus_leader_schedule_window_size: Option<u32>,

    /// Maximum size of a system Move package object, in bytes. System packages
    /// are published by the network rather than by users, so they are held to a
    /// larger bound than `max_move_package_size`. When unset, system packages
    /// are bound by `max_move_package_size` like any other package.
    max_move_system_package_size: Option<u64>,

    // Cost param for the Move native function
    // `public_key::verify_builtin_authenticator_signature_impl(public_key: &PublicKey,
    // signature: &vector<u8>): bool`, the signature check of the built-in Move
    // authenticators. It runs only while a built-in authenticator authenticates a
    // transaction.
    public_key_verify_builtin_authenticator_signature_impl_cost_base: Option<u64>,
    // Cost param for the same native, per byte of the signature. It is charged with the base
    // cost, before the signature is decoded.
    public_key_verify_builtin_authenticator_signature_impl_cost_per_byte: Option<u64>,
    // Cost params for the same native, per signature the decoded signature carries, by its
    // scheme: one for a single key, and one per member signature for a MultiSig.
    public_key_verify_builtin_authenticator_signature_impl_ed25519_cost: Option<u64>,
    public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost: Option<u64>,
    public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost: Option<u64>,
    public_key_verify_builtin_authenticator_signature_impl_passkey_cost: Option<u64>,

    // Cost param for the Move native function `ed25519::ed25519_validate_pubkey(public_key:
    // &vector<u8>): bool`
    ed25519_ed25519_validate_pubkey_cost_base: Option<u64>,
    // Cost param for the Move native function `ecdsa_k1::secp256k1_validate_pubkey(public_key:
    // &vector<u8>): bool`
    ecdsa_k1_secp256k1_validate_pubkey_cost_base: Option<u64>,
    // Cost param for the Move native function `ecdsa_r1::secp256r1_validate_pubkey(public_key:
    // &vector<u8>): bool`
    ecdsa_r1_secp256r1_validate_pubkey_cost_base: Option<u64>,
    // Cost param for the Move native function `multisig::multisig_validate_pubkey(public_key:
    // &vector<u8>): bool`
    multisig_multisig_validate_pubkey_cost_base: Option<u64>,
    // Cost param for the Move native function `public_key::to_iota_address_impl(flag: u8,
    // raw_bytes: &vector<u8>): address`
    public_key_to_iota_address_impl_cost_base: Option<u64>,
    // Cost params for the Move native function
    // `public_key::verify_personal_message_signature_impl(public_key: &PublicKey, signature:
    // &vector<u8>, message: &vector<u8>): bool`
    public_key_verify_personal_message_signature_impl_cost_base: Option<u64>,
    public_key_verify_personal_message_signature_impl_msg_cost_per_byte: Option<u64>,
    public_key_verify_personal_message_signature_impl_sig_cost_per_byte: Option<u64>,
    // Cost param for the Move native function `tx_context::native_chain_identifier():
    // vector<u8>`
    tx_context_chain_identifier_cost_base: Option<u64>,

    // Upper bound on the computation units a `ClaimAccount` is charged, after rounding.
    //
    // The claim runs a fixed pipeline with no user code, so its cost is bounded by this many
    // units at the transaction's own gas price plus the storage bound below. Requiring the
    // budget to clear that sum rejects, from the transaction bytes alone, a claim that would
    // run out of gas at execution.
    claim_account_max_computation_units: Option<u64>,
    // Upper bound on the bytes a `ClaimAccount` stores beyond its raw public key bytes: the
    // account object, its authenticator function reference and the field holding the key.
    claim_account_storage_bytes_bound: Option<u64>,

    /// Maximum total abstract size of child values loaded from storage in a
    /// transaction.
    object_runtime_max_loaded_child_value_size: Option<u64>,

    /// Maximum number of "type nodes" that can be instantiated in a single function.
    max_generic_instantiation_type_nodes_per_function: Option<u64>,

    /// Maximum number of "type nodes" that can be instantiated in a module.
    max_generic_instantiation_type_nodes_per_module: Option<u64>,

    // Cost param for the Move native function `bcs::to_bytes<T>(&T): vector<u8>`, per abstract
    // unit of the input.
    bcs_per_input_abstract_unit_cost: Option<u64>,

    /// The most failed claims of an address in an epoch, where an address can
    /// be claimed again after a failed claim. An address with that many is
    /// not claimed, and no further claim of it is accepted until the epoch
    /// ends.
    claim_account_max_failed_claims_per_address: Option<u64>,
}

// feature flags
impl ProtocolConfig {
    // Add checks for feature flag support here, e.g.:
    // pub fn check_new_protocol_feature_supported(&self) -> Result<(), Error> {
    //     if self.feature_flags.new_protocol_feature_supported {
    //         Ok(())
    //     } else {
    //         Err(Error(format!(
    //             "new_protocol_feature is not supported at {:?}",
    //             self.version
    //         )))
    //     }
    // }

    pub fn disable_invariant_violation_check_in_swap_loc(&self) -> bool {
        self.feature_flags
            .disable_invariant_violation_check_in_swap_loc
    }

    pub fn no_extraneous_module_bytes(&self) -> bool {
        self.feature_flags.no_extraneous_module_bytes
    }

    pub fn consensus_transaction_ordering(&self) -> ConsensusTransactionOrdering {
        self.feature_flags.consensus_transaction_ordering
    }

    pub fn dkg_version(&self) -> u64 {
        // Version 0 was deprecated and removed, the default is 1 if not set.
        self.random_beacon_dkg_version.unwrap_or(1)
    }

    pub fn hardened_otw_check(&self) -> bool {
        self.feature_flags.hardened_otw_check
    }

    pub fn enable_poseidon(&self) -> bool {
        self.feature_flags.enable_poseidon
    }

    pub fn enable_group_ops_native_function_msm(&self) -> bool {
        self.feature_flags.enable_group_ops_native_function_msm
    }

    pub fn per_object_congestion_control_mode(&self) -> PerObjectCongestionControlMode {
        self.feature_flags.per_object_congestion_control_mode
    }

    pub fn enable_vdf(&self) -> bool {
        self.feature_flags.enable_vdf
    }

    pub fn passkey_auth(&self) -> bool {
        self.feature_flags.passkey_auth
    }

    pub fn max_transaction_size_bytes(&self) -> u64 {
        // Provide a default value if protocol config version is too low.
        self.consensus_max_transaction_size_bytes
            .unwrap_or(256 * 1024)
    }

    pub fn max_transactions_in_block_bytes(&self) -> u64 {
        if cfg!(msim) {
            256 * 1024
        } else {
            self.consensus_max_transactions_in_block_bytes
                .unwrap_or(512 * 1024)
        }
    }

    pub fn max_num_transactions_in_block(&self) -> u64 {
        if cfg!(msim) {
            8
        } else {
            self.consensus_max_num_transactions_in_block.unwrap_or(512)
        }
    }

    pub fn rethrow_serialization_type_layout_errors(&self) -> bool {
        self.feature_flags.rethrow_serialization_type_layout_errors
    }

    pub fn relocate_event_module(&self) -> bool {
        self.feature_flags.relocate_event_module
    }

    pub fn protocol_defined_base_fee(&self) -> bool {
        self.feature_flags.protocol_defined_base_fee
    }

    pub fn uncompressed_g1_group_elements(&self) -> bool {
        self.feature_flags.uncompressed_g1_group_elements
    }

    pub fn disallow_new_modules_in_deps_only_packages(&self) -> bool {
        self.feature_flags
            .disallow_new_modules_in_deps_only_packages
    }

    pub fn native_charging_v2(&self) -> bool {
        self.feature_flags.native_charging_v2
    }

    pub fn gc_depth(&self) -> u32 {
        if cfg!(msim) {
            // exercise a very low gc_depth
            min(5, self.consensus_gc_depth.unwrap_or(0))
        } else {
            self.consensus_gc_depth.unwrap_or(0)
        }
    }

    pub fn max_acknowledgments_per_block(&self, committee_size: usize) -> usize {
        2 * committee_size
    }

    pub fn max_commit_votes_per_block(&self, committee_size: usize) -> usize {
        committee_size
    }

    pub fn variant_nodes(&self) -> bool {
        self.feature_flags.variant_nodes
    }

    pub fn congestion_control_min_free_execution_slot(&self) -> bool {
        self.feature_flags
            .congestion_control_min_free_execution_slot
    }

    pub fn accept_passkey_in_multisig(&self) -> bool {
        self.feature_flags.accept_passkey_in_multisig
    }

    /// Check if the gas price feedback mechanism (which is used for
    /// transactions cancelled due to shared object congestion) is enabled
    pub fn congestion_control_gas_price_feedback_mechanism(&self) -> bool {
        self.feature_flags
            .congestion_control_gas_price_feedback_mechanism
    }

    pub fn validate_identifier_inputs(&self) -> bool {
        self.feature_flags.validate_identifier_inputs
    }

    pub fn minimize_child_object_mutations(&self) -> bool {
        self.feature_flags.minimize_child_object_mutations
    }

    pub fn dependency_linkage_error(&self) -> bool {
        self.feature_flags.dependency_linkage_error
    }

    pub fn additional_multisig_checks(&self) -> bool {
        self.feature_flags.additional_multisig_checks
    }

    pub fn consensus_num_requested_prior_commits_at_startup(&self) -> u32 {
        // TODO: this will eventually be the max of some number of other
        // parameters.
        0
    }

    pub fn normalize_ptb_arguments(&self) -> bool {
        self.feature_flags.normalize_ptb_arguments
    }

    pub fn select_committee_from_eligible_validators(&self) -> bool {
        let res = self.feature_flags.select_committee_from_eligible_validators;
        assert!(
            !res || (self.protocol_defined_base_fee()
                && self.max_committee_members_count_as_option().is_some()),
            "select_committee_from_eligible_validators requires protocol_defined_base_fee and max_committee_members_count to be set"
        );
        res
    }

    pub fn track_non_committee_eligible_validators(&self) -> bool {
        self.feature_flags.track_non_committee_eligible_validators
    }

    pub fn select_committee_supporting_next_epoch_version(&self) -> bool {
        let res = self
            .feature_flags
            .select_committee_supporting_next_epoch_version;
        assert!(
            !res || (self.track_non_committee_eligible_validators()
                && self.select_committee_from_eligible_validators()),
            "select_committee_supporting_next_epoch_version requires select_committee_from_eligible_validators to be set"
        );
        res
    }

    /// Whether a block whose transactions reached their acknowledgment quorum
    /// before its header was traversed is committed once its header is
    /// traversed.
    ///
    /// # Panics
    ///
    /// If the flag is set without
    /// `consensus_commit_transactions_only_for_traversed_headers`.
    pub fn consensus_commit_transactions_once_traversed(&self) -> bool {
        let res = self
            .feature_flags
            .consensus_commit_transactions_once_traversed;
        assert!(
            !res || self
                .feature_flags
                .consensus_commit_transactions_only_for_traversed_headers,
            "consensus_commit_transactions_once_traversed requires consensus_commit_transactions_only_for_traversed_headers to be enabled"
        );
        res
    }

    /// Check whether congestion limit overshoot is enabled in the gas price
    /// feedback mechanism.
    pub fn congestion_limit_overshoot_in_gas_price_feedback_mechanism(&self) -> bool {
        self.feature_flags
            .congestion_limit_overshoot_in_gas_price_feedback_mechanism
    }

    /// Check whether a separate gas price feedback mechanism is used for
    /// randomness transactions.
    pub fn separate_gas_price_feedback_mechanism_for_randomness(&self) -> bool {
        self.feature_flags
            .separate_gas_price_feedback_mechanism_for_randomness
    }

    pub fn metadata_in_module_bytes(&self) -> bool {
        self.feature_flags.metadata_in_module_bytes
    }

    pub fn publish_package_metadata(&self) -> bool {
        self.feature_flags.publish_package_metadata
    }

    pub fn enable_move_authentication(&self) -> bool {
        self.feature_flags.enable_move_authentication
    }

    pub fn additional_borrow_checks(&self) -> bool {
        self.feature_flags.additional_borrow_checks
    }

    pub fn enable_move_authentication_for_sponsor(&self) -> bool {
        let enable_move_authentication_for_sponsor =
            self.feature_flags.enable_move_authentication_for_sponsor;
        assert!(
            !enable_move_authentication_for_sponsor || self.enable_move_authentication(),
            "enable_move_authentication_for_sponsor requires enable_move_authentication to be set"
        );
        enable_move_authentication_for_sponsor
    }

    pub fn pass_validator_scores_to_advance_epoch(&self) -> bool {
        self.feature_flags.pass_validator_scores_to_advance_epoch
    }

    pub fn calculate_validator_scores(&self) -> bool {
        let calculate_validator_scores = self.feature_flags.calculate_validator_scores;
        assert!(
            !calculate_validator_scores || self.scorer_version.is_some(),
            "calculate_validator_scores requires scorer_version to be set"
        );
        calculate_validator_scores
    }

    pub fn adjust_rewards_by_score(&self) -> bool {
        let adjust = self.feature_flags.adjust_rewards_by_score;
        assert!(
            !adjust || (self.scorer_version.is_some() && self.calculate_validator_scores()),
            "adjust_rewards_by_score requires scorer_version to be set"
        );
        adjust
    }

    pub fn pass_calculated_validator_scores_to_advance_epoch(&self) -> bool {
        let pass = self
            .feature_flags
            .pass_calculated_validator_scores_to_advance_epoch;
        assert!(
            !pass
                || (self.pass_validator_scores_to_advance_epoch()
                    && self.calculate_validator_scores()),
            "pass_calculated_validator_scores_to_advance_epoch requires pass_validator_scores_to_advance_epoch and calculate_validator_scores to be enabled"
        );
        pass
    }

    pub fn move_native_tx_context(&self) -> bool {
        self.feature_flags.move_native_tx_context
    }

    pub fn pre_consensus_sponsor_only_move_authentication(&self) -> bool {
        let pre_consensus_sponsor_only_move_authentication = self
            .feature_flags
            .pre_consensus_sponsor_only_move_authentication;
        if pre_consensus_sponsor_only_move_authentication {
            assert!(
                self.enable_move_authentication(),
                "pre_consensus_sponsor_only_move_authentication requires enable_move_authentication to be set"
            );
            assert!(
                self.enable_move_authentication_for_sponsor(),
                "pre_consensus_sponsor_only_move_authentication requires enable_move_authentication_for_sponsor to be set"
            );
        }
        pre_consensus_sponsor_only_move_authentication
    }

    pub fn always_advance_dkg_to_resolution(&self) -> bool {
        self.feature_flags.always_advance_dkg_to_resolution
    }

    pub fn enable_pcool_flow(&self) -> bool {
        self.feature_flags.enable_pcool_flow
    }

    pub fn validator_metadata_verify_v2(&self) -> bool {
        self.feature_flags.validator_metadata_verify_v2
    }

    pub fn commits_per_schedule(&self) -> u32 {
        let commits_per_schedule = if cfg!(msim) {
            // Exercise faster leader-schedule rotation in simtests.
            min(10, self.consensus_commits_per_schedule.unwrap_or(300))
        } else {
            self.consensus_commits_per_schedule.unwrap_or(300)
        };
        assert!(
            commits_per_schedule > 0,
            "consensus_commits_per_schedule must be greater than 0"
        );
        commits_per_schedule
    }

    pub fn leader_schedule_window_size(&self) -> u32 {
        let window_size = if cfg!(msim) {
            // Keep the scoring window commensurate with the msim-scaled
            // commit sync parameters.
            min(
                20,
                self.consensus_leader_schedule_window_size.unwrap_or(600),
            )
        } else {
            self.consensus_leader_schedule_window_size.unwrap_or(600)
        };
        assert!(
            window_size >= self.commits_per_schedule(),
            "consensus_leader_schedule_window_size must be at least consensus_commits_per_schedule"
        );
        window_size
    }

    pub fn max_ptb_value_size_v2(&self) -> bool {
        self.feature_flags.max_ptb_value_size_v2
    }

    pub fn deny_authenticator_packages(&self) -> bool {
        self.feature_flags.deny_authenticator_packages
    }

    pub fn package_metadata_with_dynamic_module_metadata(&self) -> bool {
        let res = self
            .feature_flags
            .package_metadata_with_dynamic_module_metadata;
        assert!(
            !res || self.publish_package_metadata(),
            "package_metadata_with_dynamic_module_metadata requires publish_package_metadata to be enabled"
        );
        res
    }

    pub fn report_move_authentication_error(&self) -> bool {
        let report_move_authentication_error = self.feature_flags.report_move_authentication_error;
        assert!(
            !report_move_authentication_error || self.enable_move_authentication(),
            "report_move_authentication_error requires enable_move_authentication to be set"
        );
        report_move_authentication_error
    }

    pub fn allow_unbounded_system_objects(&self) -> bool {
        self.feature_flags.allow_unbounded_system_objects
    }

    pub fn reject_immutable_account_objects(&self) -> bool {
        let reject_immutable_account_objects = self.feature_flags.reject_immutable_account_objects;
        assert!(
            !reject_immutable_account_objects || self.enable_move_authentication(),
            "reject_immutable_account_objects requires enable_move_authentication to be set"
        );
        reject_immutable_account_objects
    }

    pub fn reject_immutable_account_creation(&self) -> bool {
        let reject_immutable_account_creation =
            self.feature_flags.reject_immutable_account_creation;
        assert!(
            !reject_immutable_account_creation || self.reject_immutable_account_objects(),
            "reject_immutable_account_creation requires reject_immutable_account_objects to be set"
        );
        reject_immutable_account_creation
    }

    pub fn validate_input_object_versions(&self) -> bool {
        self.feature_flags.validate_input_object_versions
    }

    pub fn check_canonical_module_version_header(&self) -> bool {
        self.feature_flags.check_canonical_module_version_header
    }

    pub fn disallow_randomness_in_move_authenticator(&self) -> bool {
        self.feature_flags.disallow_randomness_in_move_authenticator
    }

    pub fn check_cyclic_dependencies(&self) -> bool {
        self.feature_flags.check_cyclic_dependencies
    }

    pub fn validate_ptb_argument_indices(&self) -> bool {
        self.feature_flags.validate_ptb_argument_indices
    }

    pub fn allow_dkg_completion_after_timeout(&self) -> bool {
        self.feature_flags.allow_dkg_completion_after_timeout
    }

    pub fn disallow_self_identifier_in_transactions(&self) -> bool {
        self.feature_flags.disallow_self_identifier_in_transactions
    }

    pub fn consensus_dedup_only_recorded_messages(&self) -> bool {
        self.feature_flags.consensus_dedup_only_recorded_messages
    }

    pub fn reject_partially_signed_mixed_ed25519_multisig(&self) -> bool {
        self.feature_flags
            .reject_partially_signed_mixed_ed25519_multisig
    }

    pub fn limit_groth16_pvk_inputs(&self) -> bool {
        self.feature_flags.limit_groth16_pvk_inputs
    }

    pub fn check_groth16_pvk_length(&self) -> bool {
        self.feature_flags.check_groth16_pvk_length
    }

    pub fn deprecate_global_storage_ops(&self) -> bool {
        self.feature_flags.deprecate_global_storage_ops
    }

    pub fn meter_instantiation_loops(&self) -> bool {
        self.feature_flags.meter_instantiation_loops
    }

    pub fn move_authenticator_type_arg_packages_as_inputs(&self) -> bool {
        self.feature_flags
            .move_authenticator_type_arg_packages_as_inputs
    }

    /// Its prerequisites are checked once, in [`Self::get_for_version`].
    pub fn enable_validator_attestation(&self) -> bool {
        self.feature_flags.enable_validator_attestation
    }

    pub fn secp256r1_ecrecover_checks_x_below_p(&self) -> bool {
        self.feature_flags.secp256r1_ecrecover_checks_x_below_p
    }

    /// Its prerequisites are checked once, in [`Self::get_for_version`].
    pub fn enable_transaction_dependencies(&self) -> bool {
        self.feature_flags.enable_transaction_dependencies
    }

    /// Has no effect without `enable_transaction_dependencies`.
    pub fn report_pending_transaction_dependency_error(&self) -> bool {
        self.feature_flags
            .report_pending_transaction_dependency_error
    }

    pub fn enable_builtin_move_authenticators(&self) -> bool {
        let enable_builtin_move_authenticators =
            self.feature_flags.enable_builtin_move_authenticators;
        if enable_builtin_move_authenticators {
            assert!(
                self.enable_move_authentication(),
                "enable_builtin_move_authenticators requires enable_move_authentication to be set"
            );
            assert!(
                self.public_key_verify_builtin_authenticator_signature_impl_cost_base
                    .is_some(),
                "enable_builtin_move_authenticators requires public_key_verify_builtin_authenticator_signature_impl_cost_base to be set"
            );
            assert!(
                self.public_key_verify_builtin_authenticator_signature_impl_cost_per_byte
                    .is_some()
                    && self
                        .public_key_verify_builtin_authenticator_signature_impl_ed25519_cost
                        .is_some()
                    && self
                        .public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost
                        .is_some()
                    && self
                        .public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost
                        .is_some()
                    && self
                        .public_key_verify_builtin_authenticator_signature_impl_passkey_cost
                        .is_some(),
                "enable_builtin_move_authenticators requires the per-byte and per-scheme costs of public_key_verify_builtin_authenticator_signature_impl to be set"
            );
        }
        enable_builtin_move_authenticators
    }

    pub fn enable_claim_account_transaction(&self) -> bool {
        let enable_claim_account_transaction = self.feature_flags.enable_claim_account_transaction;
        if enable_claim_account_transaction {
            // A claimed account is authenticated by the built-in authenticator
            // of its key's scheme, so without them it could never send a
            // transaction, and an address can only be claimed once.
            assert!(
                self.enable_builtin_move_authenticators(),
                "enable_claim_account_transaction requires enable_builtin_move_authenticators to be set"
            );
            // The validity check rejects a claim whose budget cannot cover the
            // pipeline, so the bounds that define that floor must be set.
            assert!(
                self.claim_account_max_computation_units.is_some()
                    && self.claim_account_storage_bytes_bound.is_some(),
                "enable_claim_account_transaction requires claim_account_max_computation_units \
                 and claim_account_storage_bytes_bound to be set"
            );
            // A claim creates a `SmartAccount`, which aborts while SmartAccounts
            // are off, and a kept claim that creates no account keeps its
            // address locked until the epoch ends.
            assert!(
                self.enable_smart_accounts(),
                "enable_claim_account_transaction requires enable_smart_accounts to be set"
            );
            // Only post-consensus validation orders two claims of one address,
            // which share no input, and keeps the second out.
            assert!(
                self.enable_pcool_flow(),
                "enable_claim_account_transaction requires enable_pcool_flow to be set"
            );
            // Otherwise the key of a claimed address could still sign for it
            // with a plain signature instead of through its account.
            assert!(
                self.reject_plain_signatures_for_explicit_accounts(),
                "enable_claim_account_transaction requires \
                 reject_plain_signatures_for_explicit_accounts to be set"
            );
        }
        enable_claim_account_transaction
    }

    pub fn enable_smart_accounts(&self) -> bool {
        let enable_smart_accounts = self.feature_flags.enable_smart_accounts;
        assert!(
            !enable_smart_accounts || self.enable_move_authentication(),
            "enable_smart_accounts requires enable_move_authentication to be set"
        );
        enable_smart_accounts
    }

    pub fn reject_plain_signatures_for_explicit_accounts(&self) -> bool {
        self.feature_flags
            .reject_plain_signatures_for_explicit_accounts
    }

    pub fn refuted_attestation_charges_nobody(&self) -> bool {
        self.feature_flags.refuted_attestation_charges_nobody
    }

    pub fn secp256r1_strict_public_keys(&self) -> bool {
        self.feature_flags.secp256r1_strict_public_keys
    }

    pub fn meter_packages_of_attested_transactions(&self) -> bool {
        self.feature_flags.meter_packages_of_attested_transactions
    }

    pub fn type_layout_cache_v2(&self) -> bool {
        self.feature_flags.type_layout_cache_v2
    }

    pub fn allow_claim_account_after_failed_claim(&self) -> bool {
        self.enable_claim_account_transaction() && self.max_concurrent_execution_workers.is_some()
    }

    pub fn charge_gas_owner_for_judge_rerun(&self) -> bool {
        self.feature_flags.charge_gas_owner_for_judge_rerun
    }
}

#[cfg(not(msim))]
static POISON_VERSION_METHODS: AtomicBool = const { AtomicBool::new(false) };

// Use a thread local in sim tests for test isolation.
#[cfg(msim)]
thread_local! {
    static POISON_VERSION_METHODS: AtomicBool = const { AtomicBool::new(false) };
}

// Instantiations for each protocol version.
impl ProtocolConfig {
    /// Get the value ProtocolConfig that are in effect during the given
    /// protocol version.
    pub fn get_for_version(version: ProtocolVersion, chain: Chain) -> Self {
        // ProtocolVersion can be deserialized so we need to check it here as well.
        assert!(
            version >= ProtocolVersion::MIN,
            "Network protocol version is {:?}, but the minimum supported version by the binary is {:?}. Please upgrade the binary.",
            version,
            ProtocolVersion::MIN.0,
        );
        assert!(
            version <= ProtocolVersion::MAX_ALLOWED,
            "Network protocol version is {:?}, but the maximum supported version by the binary is {:?}. Please upgrade the binary.",
            version,
            ProtocolVersion::MAX_ALLOWED.0,
        );

        let mut ret = Self::get_for_version_impl(version, chain);
        ret.version = version;
        ret = Self::apply_test_overrides(version, ret);

        if std::env::var("IOTA_PROTOCOL_CONFIG_OVERRIDE_ENABLE").is_ok() {
            warn!(
                "overriding ProtocolConfig settings with custom settings; this may break non-local networks"
            );
            ret.apply_env_overrides(&std::env::vars().collect::<Vec<_>>());
        }

        // Devnet runs the P-COOL flow from version 32, before the settings it
        // requires exist; only versions from 39 on are checked for them. A test
        // override can return the config of another version, so the check
        // reads the version of the config returned.
        let pcool_requirements_apply =
            ret.feature_flags.enable_pcool_flow && ret.version >= ProtocolVersion::new(39);
        // Post-consensus validation meters published packages with the
        // verifier limits from this config, and reads the regex check budget
        // through the panicking accessor.
        assert!(
            !pcool_requirements_apply || ret.max_meter_ticks_regex_reference_safety.is_some(),
            "enable_pcool_flow requires max_meter_ticks_regex_reference_safety"
        );
        // For the same reason, the consensus handler must not skip a message
        // as a duplicate of one that was dropped without being recorded, as
        // its cache of such messages differs between validators.
        assert!(
            !pcool_requirements_apply || ret.feature_flags.consensus_dedup_only_recorded_messages,
            "enable_pcool_flow requires consensus_dedup_only_recorded_messages"
        );
        // With a distance of 0, the consensus handler processing commit C
        // would wait for C itself to be fully executed, which cannot happen
        // before the handler finishes processing C.
        assert!(
            !pcool_requirements_apply
                || ret
                    .pcool_deterministic_validation_horizon_distance
                    .is_some_and(|distance| distance > 0),
            "enable_pcool_flow requires a positive pcool_deterministic_validation_horizon_distance"
        );
        // Without the sender's authenticator run before consensus, a sponsor
        // alone could get a transaction sequenced that locks a Move account's
        // owned objects.
        assert!(
            !pcool_requirements_apply
                || !ret
                    .feature_flags
                    .pre_consensus_sponsor_only_move_authentication,
            "enable_pcool_flow excludes pre_consensus_sponsor_only_move_authentication"
        );
        // The injection cannot chunk updates without its limit.
        assert!(
            !pcool_requirements_apply || ret.deny_rule_update_max_entries_per_tx.is_some(),
            "enable_pcool_flow requires deny_rule_update_max_entries_per_tx"
        );
        // A deny-rule update chunk must always execute, or the object falls
        // permanently behind the mirrored state on every validator at once.
        // The binding limits are `max_event_emit_size` (the update event
        // carries every entry, ~32 bytes each) and the object-runtime store
        // entries touched when removals re-link `LinkedTable` nodes — neither
        // expressible as an entry count here, so the constant keeps a wide
        // margin below them (tightest is roughly 5000 entries).
        const DENY_RULE_UPDATE_MAX_ENTRIES_PER_TX_CEILING: u64 = 2048;
        assert!(
            ret.deny_rule_update_max_entries_per_tx
                .is_none_or(|max_entries| {
                    max_entries > 0
                        && max_entries <= DENY_RULE_UPDATE_MAX_ENTRIES_PER_TX_CEILING
                        && [
                            ret.max_num_new_move_object_ids_system_tx,
                            ret.max_num_deleted_move_object_ids_system_tx,
                            ret.object_runtime_max_num_cached_objects_system_tx,
                            ret.object_runtime_max_num_store_entries_system_tx,
                        ]
                        .iter()
                        .all(|limit| limit.is_none_or(|limit| max_entries <= limit))
                }),
            "deny_rule_update_max_entries_per_tx must be positive, at most {DENY_RULE_UPDATE_MAX_ENTRIES_PER_TX_CEILING}, and within the system transaction object limits"
        );

        // Scorer version 3 reads the absences that this setting turns on.
        assert!(
            ret.scorer_version.is_none_or(|version| version < 3)
                || ret.consensus_absent_rounds_min_gap.is_some(),
            "scorer_version 3 and above require consensus_absent_rounds_min_gap"
        );

        if let Some(execution_workers) = ret.max_concurrent_execution_workers {
            assert!(
                execution_workers > 0,
                "max_concurrent_execution_workers must be positive"
            );
            assert!(
                ret.enable_pcool_flow(),
                "max_concurrent_execution_workers requires enable_pcool_flow"
            );
            assert!(
                ret.max_accumulated_txn_cost_per_object_in_mysticeti_commit
                    .is_some(),
                "max_concurrent_execution_workers requires \
                 max_accumulated_txn_cost_per_object_in_mysticeti_commit"
            );
            // Under `None` every estimated duration is 0, so the workers never
            // fill.
            assert!(
                !ret.per_object_congestion_control_mode().is_none(),
                "max_concurrent_execution_workers requires a per_object_congestion_control_mode \
                 other than None"
            );
            // The gas price feedback mechanism carries the suggested gas price
            // of a transaction cancelled for execution-worker congestion.
            assert!(
                ret.congestion_control_gas_price_feedback_mechanism(),
                "max_concurrent_execution_workers requires \
                 congestion_control_gas_price_feedback_mechanism"
            );
            // Randomness-using transactions are scheduled onto the same
            // workers, so one suggested gas price calculator serves them all.
            assert!(
                !ret.separate_gas_price_feedback_mechanism_for_randomness(),
                "max_concurrent_execution_workers excludes \
                 separate_gas_price_feedback_mechanism_for_randomness"
            );
        }

        if ret.enable_validator_attestation() {
            assert!(
                ret.enable_pcool_flow(),
                "enable_validator_attestation requires enable_pcool_flow to be set"
            );
            assert!(
                ret.report_move_authentication_error(),
                "enable_validator_attestation requires report_move_authentication_error to be set"
            );
            // The attestation verdicts are certified in the summary's version 2.
            assert!(
                ret.checkpoint_summary_version_specific_data == Some(2),
                "enable_validator_attestation requires checkpoint_summary_version_specific_data = 2"
            );
            // Execution and the attestor's dry run limit the Move
            // authenticators to `max_auth_gas`.
            assert!(
                ret.max_auth_gas.is_some(),
                "enable_validator_attestation requires max_auth_gas to be set"
            );
        }
        if ret.attestation_max_refuted_units_squared.is_some() {
            assert!(
                ret.enable_validator_attestation(),
                "attestation_max_refuted_units_squared requires enable_validator_attestation"
            );
            assert!(
                ret.pass_validator_scores_to_advance_epoch(),
                "attestation_max_refuted_units_squared requires \
                 pass_validator_scores_to_advance_epoch"
            );
        }
        if ret.attestation_freshness_window_commits.is_some() {
            assert!(
                ret.enable_validator_attestation(),
                "attestation_freshness_window_commits requires enable_validator_attestation"
            );
        }
        // Only a gas owner whose payment the judge's answer decides can be
        // charged for the re-run, and without `refuted_attestation_charges_nobody`
        // the answer does not decide for one that authorized the transaction.
        if ret.charge_gas_owner_for_judge_rerun() {
            assert!(
                ret.enable_validator_attestation(),
                "charge_gas_owner_for_judge_rerun requires enable_validator_attestation"
            );
            assert!(
                ret.refuted_attestation_charges_nobody(),
                "charge_gas_owner_for_judge_rerun requires refuted_attestation_charges_nobody"
            );
        }
        // Without `report_pending_transaction_dependency_error`, a transaction
        // without shared inputs that waits too long for its dependency is
        // cancelled through its gas object, which carries the suggested gas
        // price.
        if ret.enable_transaction_dependencies() {
            assert!(
                ret.congestion_control_gas_price_feedback_mechanism(),
                "enable_transaction_dependencies requires \
                 congestion_control_gas_price_feedback_mechanism to be set"
            );
        }

        ret
    }

    /// Applies the overrides among `vars`, environment variables as name and
    /// value, under the `IOTA_PROTOCOL_CONFIG_OVERRIDE` and
    /// `IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE` prefixes.
    ///
    /// # Panics
    ///
    /// If an override does not parse.
    fn apply_env_overrides(&mut self, vars: &[(String, String)]) {
        let vars = || {
            vars.iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
        };

        // First, deserialize the top-level ProtocolConfig fields
        let overrides: ProtocolConfigOptional =
            serde_env::from_iter_with_prefix(vars(), "IOTA_PROTOCOL_CONFIG_OVERRIDE")
                .expect("failed to parse ProtocolConfig override env variables");
        overrides.apply_to(self);

        // Then, separately deserialize FeatureFlags fields
        let feature_flag_overrides: FeatureFlagsOptional =
            serde_env::from_iter_with_prefix(vars(), "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE")
                .expect("failed to parse ProtocolConfig feature flags override env variables");

        // An environment override cannot unset an optional setting, so
        // turning the P-COOL flow off this way also turns off
        // execution-worker congestion control, which cannot run without it.
        if feature_flag_overrides.enable_pcool_flow == Some(false) {
            self.max_concurrent_execution_workers = None;
        }
        feature_flag_overrides.apply_to(&mut self.feature_flags);

        // An environment override can switch attestation off but cannot
        // unset a parameter, so the parameters that require it go with
        // the flag.
        if !self.feature_flags.enable_validator_attestation {
            self.unset_attestation_parameters();
        }
        // The re-run charge requires `refuted_attestation_charges_nobody`, so
        // it goes with that flag as well.
        if !self.feature_flags.refuted_attestation_charges_nobody {
            self.feature_flags.charge_gas_owner_for_judge_rerun = false;
        }
    }

    /// Unsets the parameters and flags [`Self::get_for_version`] accepts only
    /// with `enable_validator_attestation`.
    fn unset_attestation_parameters(&mut self) {
        self.attestation_max_refuted_units_squared = None;
        self.attestation_freshness_window_commits = None;
        self.feature_flags.charge_gas_owner_for_judge_rerun = false;
    }

    /// Get the value ProtocolConfig that are in effect during the given
    /// protocol version. Or none if the version is not supported.
    ///
    /// Overrides from [`Self::apply_base_overrides_for_testing`] and
    /// [`Self::apply_overrides_for_testing`] apply. If an override returns
    /// the same config for every version, this returns that config even when
    /// it belongs to another protocol version.
    pub fn get_for_version_if_supported(version: ProtocolVersion, chain: Chain) -> Option<Self> {
        if version.0 >= ProtocolVersion::MIN.0 && version.0 <= ProtocolVersion::MAX_ALLOWED.0 {
            let mut ret = Self::get_for_version_impl(version, chain);
            ret.version = version;
            Some(Self::apply_test_overrides(version, ret))
        } else {
            None
        }
    }

    #[cfg(not(msim))]
    pub fn poison_get_for_min_version() {
        POISON_VERSION_METHODS.store(true, Ordering::Relaxed);
    }

    #[cfg(not(msim))]
    fn load_poison_get_for_min_version() -> bool {
        POISON_VERSION_METHODS.load(Ordering::Relaxed)
    }

    #[cfg(msim)]
    pub fn poison_get_for_min_version() {
        POISON_VERSION_METHODS.with(|p| p.store(true, Ordering::Relaxed));
    }

    #[cfg(msim)]
    fn load_poison_get_for_min_version() -> bool {
        POISON_VERSION_METHODS.with(|p| p.load(Ordering::Relaxed))
    }

    pub fn convert_type_argument_error(&self) -> bool {
        self.feature_flags.convert_type_argument_error
    }

    /// Convenience to get the constants at the current minimum supported
    /// version. Mainly used by client code that may not yet be
    /// protocol-version aware.
    pub fn get_for_min_version() -> Self {
        if Self::load_poison_get_for_min_version() {
            panic!("get_for_min_version called on validator");
        }
        ProtocolConfig::get_for_version(ProtocolVersion::MIN, Chain::Unknown)
    }

    /// CAREFUL! - You probably want to use `get_for_version` instead.
    ///
    /// Convenience to get the constants at the current maximum supported
    /// version. Mainly used by genesis. Note well that this function uses
    /// the max version supported locally by the node, which is not
    /// necessarily the current version of the network. ALSO, this function
    /// disregards chain specific config (by using Chain::Unknown), thereby
    /// potentially returning a protocol config that is incorrect for some
    /// feature flags. Definitely safe for testing and for protocol version
    /// 11 and prior.
    #[expect(non_snake_case)]
    pub fn get_for_max_version_UNSAFE() -> Self {
        if Self::load_poison_get_for_min_version() {
            panic!("get_for_max_version_UNSAFE called on validator");
        }
        ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown)
    }

    fn get_for_version_impl(version: ProtocolVersion, chain: Chain) -> Self {
        #[cfg(msim)]
        {
            // populate the fake simulator version # with a different base tx cost.
            if version > ProtocolVersion::MAX {
                let mut config = Self::get_for_version_impl(ProtocolVersion::MAX, Chain::Unknown);
                config.base_tx_cost_fixed = Some(config.base_tx_cost_fixed() + 1000);
                return config;
            }
        }

        // IMPORTANT: Never modify the value of any constant for a pre-existing protocol
        // version. To change the values here you must create a new protocol
        // version with the new values!
        let mut cfg = Self {
            version,

            feature_flags: Default::default(),

            max_tx_size_bytes: Some(128 * 1024),
            // We need this number to be at least 100x less than
            // `max_serialized_tx_effects_size_bytes`otherwise effects can be huge
            max_input_objects: Some(2048),
            max_serialized_tx_effects_size_bytes: Some(512 * 1024),
            max_serialized_tx_effects_size_bytes_system_tx: Some(512 * 1024 * 16),
            max_gas_payment_objects: Some(256),
            max_modules_in_publish: Some(64),
            max_package_dependencies: Some(32),
            max_arguments: Some(512),
            max_type_arguments: Some(16),
            max_type_argument_depth: Some(16),
            max_pure_argument_size: Some(16 * 1024),
            max_programmable_tx_commands: Some(1024),
            move_binary_format_version: Some(7),
            min_move_binary_format_version: Some(6),
            binary_module_handles: Some(100),
            binary_struct_handles: Some(300),
            binary_function_handles: Some(1500),
            binary_function_instantiations: Some(750),
            binary_signatures: Some(1000),
            binary_constant_pool: Some(4000),
            binary_identifiers: Some(10000),
            binary_address_identifiers: Some(100),
            binary_struct_defs: Some(200),
            binary_struct_def_instantiations: Some(100),
            binary_function_defs: Some(1000),
            binary_field_handles: Some(500),
            binary_field_instantiations: Some(250),
            binary_friend_decls: Some(100),
            binary_enum_defs: None,
            binary_enum_def_instantiations: None,
            binary_variant_handles: None,
            binary_variant_instantiation_handles: None,
            max_move_object_size: Some(250 * 1024),
            max_move_package_size: Some(100 * 1024),
            max_publish_or_upgrade_per_ptb: Some(5),
            // max gas budget for an authentication is in NANOS
            max_auth_gas: None,
            // max gas budget is in NANOS and an absolute value 50IOTA
            max_tx_gas: Some(50_000_000_000),
            max_gas_price: Some(100_000),
            max_gas_computation_bucket: Some(5_000_000),
            max_loop_depth: Some(5),
            max_generic_instantiation_length: Some(32),
            max_function_parameters: Some(128),
            max_basic_blocks: Some(1024),
            max_value_stack_size: Some(1024),
            max_type_nodes: Some(256),
            max_push_size: Some(10000),
            max_struct_definitions: Some(200),
            max_function_definitions: Some(1000),
            max_fields_in_struct: Some(32),
            max_dependency_depth: Some(100),
            max_num_event_emit: Some(1024),
            max_num_new_move_object_ids: Some(2048),
            max_num_new_move_object_ids_system_tx: Some(2048 * 16),
            max_num_deleted_move_object_ids: Some(2048),
            max_num_deleted_move_object_ids_system_tx: Some(2048 * 16),
            max_num_transferred_move_object_ids: Some(2048),
            max_num_transferred_move_object_ids_system_tx: Some(2048 * 16),
            max_event_emit_size: Some(250 * 1024),
            max_move_vector_len: Some(256 * 1024),
            max_type_to_layout_nodes: None,
            max_ptb_value_size: None,

            max_back_edges_per_function: Some(10_000),
            max_back_edges_per_module: Some(10_000),

            max_verifier_meter_ticks_per_function: Some(16_000_000),

            max_meter_ticks_per_module: Some(16_000_000),
            max_meter_ticks_per_package: Some(16_000_000),
            max_meter_ticks_regex_reference_safety: None,
            max_instantiation_loop_graph_edges: None,

            object_runtime_max_num_cached_objects: Some(1000),
            object_runtime_max_num_cached_objects_system_tx: Some(1000 * 16),
            object_runtime_max_num_store_entries: Some(1000),
            object_runtime_max_num_store_entries_system_tx: Some(1000 * 16),
            // min gas budget is in NANOS and an absolute value 1000 NANOS or 0.000001IOTA
            base_tx_cost_fixed: Some(1_000),
            package_publish_cost_fixed: Some(1_000),
            base_tx_cost_per_byte: Some(0),
            package_publish_cost_per_byte: Some(80),
            obj_access_cost_read_per_byte: Some(15),
            obj_access_cost_mutate_per_byte: Some(40),
            obj_access_cost_delete_per_byte: Some(40),
            obj_access_cost_verify_per_byte: Some(200),
            obj_data_cost_refundable: Some(100),
            obj_metadata_cost_non_refundable: Some(50),
            gas_model_version: Some(1),
            storage_rebate_rate: Some(10000),
            // Change reward slashing rate to 100%.
            reward_slashing_rate: Some(10000),
            storage_gas_price: Some(76),
            base_gas_price: None,
            // The initial subsidy (target reward) for validators per epoch.
            // Refer to the IOTA tokenomics for the origin of this value.
            validator_target_reward: Some(767_000 * 1_000_000_000),
            max_transactions_per_checkpoint: Some(10_000),
            max_checkpoint_size_bytes: Some(30 * 1024 * 1024),

            // For now, perform upgrades with a bare quorum of validators.
            buffer_stake_for_protocol_upgrade_bps: Some(5000),

            // === Native Function Costs ===
            // `address` module
            // Cost params for the Move native function `address::from_bytes(bytes: vector<u8>)`
            address_from_bytes_cost_base: Some(52),
            // Cost params for the Move native function `address::to_u256(address): u256`
            address_to_u256_cost_base: Some(52),
            // Cost params for the Move native function `address::from_u256(u256): address`
            address_from_u256_cost_base: Some(52),

            // `config` module
            // Cost params for the Move native function `read_setting_impl``
            config_read_setting_impl_cost_base: Some(100),
            config_read_setting_impl_cost_per_byte: Some(40),

            // `dynamic_field` module
            // Cost params for the Move native function `hash_type_and_key<K: copy + drop +
            // store>(parent: address, k: K): address`
            dynamic_field_hash_type_and_key_cost_base: Some(100),
            dynamic_field_hash_type_and_key_type_cost_per_byte: Some(2),
            dynamic_field_hash_type_and_key_value_cost_per_byte: Some(2),
            dynamic_field_hash_type_and_key_type_tag_cost_per_byte: Some(2),
            // Cost params for the Move native function `add_child_object<Child: key>(parent:
            // address, child: Child)`
            dynamic_field_add_child_object_cost_base: Some(100),
            dynamic_field_add_child_object_type_cost_per_byte: Some(10),
            dynamic_field_add_child_object_value_cost_per_byte: Some(10),
            dynamic_field_add_child_object_struct_tag_cost_per_byte: Some(10),
            // Cost params for the Move native function `borrow_child_object_mut<Child: key>(parent:
            // &mut UID, id: address): &mut Child`
            dynamic_field_borrow_child_object_cost_base: Some(100),
            dynamic_field_borrow_child_object_child_ref_cost_per_byte: Some(10),
            dynamic_field_borrow_child_object_type_cost_per_byte: Some(10),
            // Cost params for the Move native function `remove_child_object<Child: key>(parent:
            // address, id: address): Child`
            dynamic_field_remove_child_object_cost_base: Some(100),
            dynamic_field_remove_child_object_child_cost_per_byte: Some(2),
            dynamic_field_remove_child_object_type_cost_per_byte: Some(2),
            // Cost params for the Move native function `has_child_object(parent: address, id:
            // address): bool`
            dynamic_field_has_child_object_cost_base: Some(100),
            // Cost params for the Move native function `has_child_object_with_ty<Child:
            // key>(parent: address, id: address): bool`
            dynamic_field_has_child_object_with_ty_cost_base: Some(100),
            dynamic_field_has_child_object_with_ty_type_cost_per_byte: Some(2),
            dynamic_field_has_child_object_with_ty_type_tag_cost_per_byte: Some(2),

            // `event` module
            // Cost params for the Move native function `event::emit<T: copy + drop>(event: T)`
            event_emit_cost_base: Some(52),
            event_emit_value_size_derivation_cost_per_byte: Some(2),
            event_emit_tag_size_derivation_cost_per_byte: Some(5),
            event_emit_output_cost_per_byte: Some(10),

            //  `object` module
            // Cost params for the Move native function `borrow_uid<T: key>(obj: &T): &UID`
            object_borrow_uid_cost_base: Some(52),
            // Cost params for the Move native function `delete_impl(id: address)`
            object_delete_impl_cost_base: Some(52),
            // Cost params for the Move native function `record_new_uid(id: address)`
            object_record_new_uid_cost_base: Some(52),

            // `transfer` module
            // Cost params for the Move native function `transfer_impl<T: key>(obj: T, recipient:
            // address)`
            transfer_transfer_internal_cost_base: Some(52),
            // Cost params for the Move native function `freeze_object<T: key>(obj: T)`
            transfer_freeze_object_cost_base: Some(52),
            // Cost params for the Move native function `share_object<T: key>(obj: T)`
            transfer_share_object_cost_base: Some(52),
            transfer_receive_object_cost_base: Some(52),

            // `tx_context` module
            // Cost params for the Move native function `transfer_impl<T: key>(obj: T, recipient:
            // address)`
            tx_context_derive_id_cost_base: Some(52),
            tx_context_fresh_id_cost_base: None,
            tx_context_sender_cost_base: None,
            tx_context_digest_cost_base: None,
            tx_context_epoch_cost_base: None,
            tx_context_epoch_timestamp_ms_cost_base: None,
            tx_context_sponsor_cost_base: None,
            tx_context_rgp_cost_base: None,
            tx_context_gas_price_cost_base: None,
            tx_context_gas_budget_cost_base: None,
            tx_context_ids_created_cost_base: None,
            tx_context_replace_cost_base: None,
            tx_context_tx_nonce_cost_base: None,
            smart_account_builtin_authenticator_key_proof_message_cost_base: None,

            // `types` module
            // Cost params for the Move native function `is_one_time_witness<T: drop>(_: &T): bool`
            types_is_one_time_witness_cost_base: Some(52),
            types_is_one_time_witness_type_tag_cost_per_byte: Some(2),
            types_is_one_time_witness_type_cost_per_byte: Some(2),

            // `validator` module
            // Cost params for the Move native function `validate_metadata_bcs(metadata:
            // vector<u8>)`
            validator_validate_metadata_cost_base: Some(52),
            validator_validate_metadata_data_cost_per_byte: Some(2),

            // Crypto
            crypto_invalid_arguments_cost: Some(100),
            // bls12381::bls12381_min_pk_verify
            bls12381_bls12381_min_sig_verify_cost_base: Some(52),
            bls12381_bls12381_min_sig_verify_msg_cost_per_byte: Some(2),
            bls12381_bls12381_min_sig_verify_msg_cost_per_block: Some(2),

            // bls12381::bls12381_min_pk_verify
            bls12381_bls12381_min_pk_verify_cost_base: Some(52),
            bls12381_bls12381_min_pk_verify_msg_cost_per_byte: Some(2),
            bls12381_bls12381_min_pk_verify_msg_cost_per_block: Some(2),

            // ecdsa_k1::ecrecover
            ecdsa_k1_ecrecover_keccak256_cost_base: Some(52),
            ecdsa_k1_ecrecover_keccak256_msg_cost_per_byte: Some(2),
            ecdsa_k1_ecrecover_keccak256_msg_cost_per_block: Some(2),
            ecdsa_k1_ecrecover_sha256_cost_base: Some(52),
            ecdsa_k1_ecrecover_sha256_msg_cost_per_byte: Some(2),
            ecdsa_k1_ecrecover_sha256_msg_cost_per_block: Some(2),

            // ecdsa_k1::decompress_pubkey
            ecdsa_k1_decompress_pubkey_cost_base: Some(52),

            // ecdsa_k1::secp256k1_verify
            ecdsa_k1_secp256k1_verify_keccak256_cost_base: Some(52),
            ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_byte: Some(2),
            ecdsa_k1_secp256k1_verify_keccak256_msg_cost_per_block: Some(2),
            ecdsa_k1_secp256k1_verify_sha256_cost_base: Some(52),
            ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_byte: Some(2),
            ecdsa_k1_secp256k1_verify_sha256_msg_cost_per_block: Some(2),

            // ecdsa_r1::ecrecover
            ecdsa_r1_ecrecover_keccak256_cost_base: Some(52),
            ecdsa_r1_ecrecover_keccak256_msg_cost_per_byte: Some(2),
            ecdsa_r1_ecrecover_keccak256_msg_cost_per_block: Some(2),
            ecdsa_r1_ecrecover_sha256_cost_base: Some(52),
            ecdsa_r1_ecrecover_sha256_msg_cost_per_byte: Some(2),
            ecdsa_r1_ecrecover_sha256_msg_cost_per_block: Some(2),

            // ecdsa_r1::secp256k1_verify
            ecdsa_r1_secp256r1_verify_keccak256_cost_base: Some(52),
            ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_byte: Some(2),
            ecdsa_r1_secp256r1_verify_keccak256_msg_cost_per_block: Some(2),
            ecdsa_r1_secp256r1_verify_sha256_cost_base: Some(52),
            ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_byte: Some(2),
            ecdsa_r1_secp256r1_verify_sha256_msg_cost_per_block: Some(2),

            // ecvrf::verify
            ecvrf_ecvrf_verify_cost_base: Some(52),
            ecvrf_ecvrf_verify_alpha_string_cost_per_byte: Some(2),
            ecvrf_ecvrf_verify_alpha_string_cost_per_block: Some(2),

            // ed25519
            ed25519_ed25519_verify_cost_base: Some(52),
            ed25519_ed25519_verify_msg_cost_per_byte: Some(2),
            ed25519_ed25519_verify_msg_cost_per_block: Some(2),

            // groth16::prepare_verifying_key
            groth16_prepare_verifying_key_bls12381_cost_base: Some(52),
            groth16_prepare_verifying_key_bn254_cost_base: Some(52),

            // groth16::verify_groth16_proof_internal
            groth16_verify_groth16_proof_internal_bls12381_cost_base: Some(52),
            groth16_verify_groth16_proof_internal_bls12381_cost_per_public_input: Some(2),
            groth16_verify_groth16_proof_internal_bn254_cost_base: Some(52),
            groth16_verify_groth16_proof_internal_bn254_cost_per_public_input: Some(2),
            groth16_verify_groth16_proof_internal_public_input_cost_per_byte: Some(2),

            // hash::blake2b256
            hash_blake2b256_cost_base: Some(52),
            hash_blake2b256_data_cost_per_byte: Some(2),
            hash_blake2b256_data_cost_per_block: Some(2),
            // hash::keccak256
            hash_keccak256_cost_base: Some(52),
            hash_keccak256_data_cost_per_byte: Some(2),
            hash_keccak256_data_cost_per_block: Some(2),

            poseidon_bn254_cost_base: None,
            poseidon_bn254_cost_per_block: None,

            // hmac::hmac_sha3_256
            hmac_hmac_sha3_256_cost_base: Some(52),
            hmac_hmac_sha3_256_input_cost_per_byte: Some(2),
            hmac_hmac_sha3_256_input_cost_per_block: Some(2),

            // group ops
            group_ops_bls12381_decode_scalar_cost: Some(52),
            group_ops_bls12381_decode_g1_cost: Some(52),
            group_ops_bls12381_decode_g2_cost: Some(52),
            group_ops_bls12381_decode_gt_cost: Some(52),
            group_ops_bls12381_scalar_add_cost: Some(52),
            group_ops_bls12381_g1_add_cost: Some(52),
            group_ops_bls12381_g2_add_cost: Some(52),
            group_ops_bls12381_gt_add_cost: Some(52),
            group_ops_bls12381_scalar_sub_cost: Some(52),
            group_ops_bls12381_g1_sub_cost: Some(52),
            group_ops_bls12381_g2_sub_cost: Some(52),
            group_ops_bls12381_gt_sub_cost: Some(52),
            group_ops_bls12381_scalar_mul_cost: Some(52),
            group_ops_bls12381_g1_mul_cost: Some(52),
            group_ops_bls12381_g2_mul_cost: Some(52),
            group_ops_bls12381_gt_mul_cost: Some(52),
            group_ops_bls12381_scalar_div_cost: Some(52),
            group_ops_bls12381_g1_div_cost: Some(52),
            group_ops_bls12381_g2_div_cost: Some(52),
            group_ops_bls12381_gt_div_cost: Some(52),
            group_ops_bls12381_g1_hash_to_base_cost: Some(52),
            group_ops_bls12381_g2_hash_to_base_cost: Some(52),
            group_ops_bls12381_g1_hash_to_cost_per_byte: Some(2),
            group_ops_bls12381_g2_hash_to_cost_per_byte: Some(2),
            group_ops_bls12381_g1_msm_base_cost: Some(52),
            group_ops_bls12381_g2_msm_base_cost: Some(52),
            group_ops_bls12381_g1_msm_base_cost_per_input: Some(52),
            group_ops_bls12381_g2_msm_base_cost_per_input: Some(52),
            group_ops_bls12381_msm_max_len: Some(32),
            group_ops_bls12381_pairing_cost: Some(52),
            group_ops_bls12381_g1_to_uncompressed_g1_cost: None,
            group_ops_bls12381_uncompressed_g1_to_g1_cost: None,
            group_ops_bls12381_uncompressed_g1_sum_base_cost: None,
            group_ops_bls12381_uncompressed_g1_sum_cost_per_term: None,
            group_ops_bls12381_uncompressed_g1_sum_max_terms: None,

            // zklogin::check_zklogin_id
            #[allow(deprecated)]
            check_zklogin_id_cost_base: Some(200),
            #[allow(deprecated)]
            // zklogin::check_zklogin_issuer
            check_zklogin_issuer_cost_base: Some(200),

            vdf_verify_vdf_cost: None,
            vdf_hash_to_input_cost: None,

            bcs_per_byte_serialized_cost: Some(2),
            bcs_legacy_min_output_size_cost: Some(1),
            bcs_failure_cost: Some(52),
            hash_sha2_256_base_cost: Some(52),
            hash_sha2_256_per_byte_cost: Some(2),
            hash_sha2_256_legacy_min_input_len_cost: Some(1),
            hash_sha3_256_base_cost: Some(52),
            hash_sha3_256_per_byte_cost: Some(2),
            hash_sha3_256_legacy_min_input_len_cost: Some(1),
            type_name_get_base_cost: Some(52),
            type_name_get_per_byte_cost: Some(2),
            string_check_utf8_base_cost: Some(52),
            string_check_utf8_per_byte_cost: Some(2),
            string_is_char_boundary_base_cost: Some(52),
            string_sub_string_base_cost: Some(52),
            string_sub_string_per_byte_cost: Some(2),
            string_index_of_base_cost: Some(52),
            string_index_of_per_byte_pattern_cost: Some(2),
            string_index_of_per_byte_searched_cost: Some(2),
            vector_empty_base_cost: Some(52),
            vector_length_base_cost: Some(52),
            vector_push_back_base_cost: Some(52),
            vector_push_back_legacy_per_abstract_memory_unit_cost: Some(2),
            vector_borrow_base_cost: Some(52),
            vector_pop_back_base_cost: Some(52),
            vector_destroy_empty_base_cost: Some(52),
            vector_swap_base_cost: Some(52),
            debug_print_base_cost: Some(52),
            debug_print_stack_trace_base_cost: Some(52),

            max_size_written_objects: Some(5 * 1000 * 1000),
            // max size of written objects during a system TXn to allow for larger writes
            // akin to `max_size_written_objects` but for system TXns
            max_size_written_objects_system_tx: Some(50 * 1000 * 1000),

            // Limits the length of a Move identifier
            max_move_identifier_len: Some(128),
            max_move_value_depth: Some(128),
            max_move_call_argument_nodes: None,
            max_move_call_argument_nodes_total: None,
            max_move_enum_variants: None,

            gas_rounding_step: Some(1_000),

            execution_version: Some(1),

            // We maintain the same total size limit for events, but increase the number of
            // events that can be emitted.
            max_event_emit_size_total: Some(
                256 /* former event count limit */ * 250 * 1024, // size limit per event
            ),

            // Taking a baby step approach, we consider only 20% by stake as bad nodes so we
            // have a 80% by stake of nodes participating in the leader committee. That
            // allow us for more redundancy in case we have validators
            // under performing - since the responsibility is shared
            // amongst more nodes. We can increase that once we do have
            // higher confidence.
            consensus_bad_nodes_stake_threshold: Some(20),

            // Max of 10 votes per hour.
            #[allow(deprecated)]
            max_jwk_votes_per_validator_per_epoch: Some(240),

            #[allow(deprecated)]
            max_age_of_jwk_in_epochs: Some(1),

            consensus_max_transaction_size_bytes: Some(256 * 1024), // 256KB

            // Assume 1KB per transaction and 500 transactions per block.
            consensus_max_transactions_in_block_bytes: Some(512 * 1024),

            random_beacon_reduction_allowed_delta: Some(800),

            random_beacon_reduction_lower_bound: Some(1000),
            random_beacon_dkg_timeout_round: Some(3000),
            random_beacon_min_round_interval_ms: Some(500),

            random_beacon_dkg_version: Some(1),

            // Assume 20_000 TPS * 5% max stake per validator / (minimum) 4 blocks per round
            // = 250 transactions per block maximum Using a higher limit
            // that is 512, to account for bursty traffic and system transactions.
            consensus_max_num_transactions_in_block: Some(512),

            max_deferral_rounds_for_congestion_control: Some(10),
            max_deferral_rounds_for_congestion_control_for_randomness: None,

            min_checkpoint_interval_ms: Some(200),

            checkpoint_rate_window_size: None,

            checkpoint_summary_version_specific_data: Some(1),
            attestor_accuracy_tolerance_percentage: None,
            attestation_max_refuted_units_squared: None,
            attestation_freshness_window_commits: None,

            max_soft_bundle_size: Some(5),

            bridge_should_try_to_finalize_committee: None,

            max_accumulated_txn_cost_per_object_in_mysticeti_commit: Some(10),

            max_committee_members_count: None,
            deny_rule_update_max_entries_per_tx: None,

            consensus_gc_depth: None,

            consensus_max_acknowledgments_per_block: None,

            max_congestion_limit_overshoot_per_commit: None,

            max_concurrent_execution_workers: None,

            pcool_deterministic_validation_horizon_distance: None,

            scorer_version: None,
            consensus_absent_rounds_min_gap: None,

            // `auth_context` module
            auth_context_digest_cost_base: None,
            auth_context_tx_data_bytes_cost_base: None,
            auth_context_tx_data_bytes_cost_per_byte: None,
            auth_context_tx_commands_cost_base: None,
            auth_context_tx_commands_cost_per_byte: None,
            auth_context_tx_inputs_cost_base: None,
            auth_context_tx_inputs_cost_per_byte: None,
            auth_context_replace_cost_base: None,
            auth_context_replace_cost_per_byte: None,
            auth_context_authenticator_function_info_v1_cost_base: None,
            consensus_commits_per_schedule: None,
            min_validator_count: None,
            max_validator_count: None,
            min_validator_joining_stake: None,
            validator_low_stake_threshold: None,
            validator_very_low_stake_threshold: None,
            validator_low_stake_grace_period: None,
            consensus_leader_schedule_window_size: None,

            max_move_system_package_size: None,

            // Built-in Move authenticators
            public_key_verify_builtin_authenticator_signature_impl_cost_base: None,
            public_key_verify_builtin_authenticator_signature_impl_cost_per_byte: None,
            public_key_verify_builtin_authenticator_signature_impl_ed25519_cost: None,
            public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost: None,
            public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost: None,
            public_key_verify_builtin_authenticator_signature_impl_passkey_cost: None,

            ed25519_ed25519_validate_pubkey_cost_base: None,
            ecdsa_k1_secp256k1_validate_pubkey_cost_base: None,
            ecdsa_r1_secp256r1_validate_pubkey_cost_base: None,
            multisig_multisig_validate_pubkey_cost_base: None,
            public_key_to_iota_address_impl_cost_base: None,
            public_key_verify_personal_message_signature_impl_cost_base: None,
            public_key_verify_personal_message_signature_impl_msg_cost_per_byte: None,
            public_key_verify_personal_message_signature_impl_sig_cost_per_byte: None,
            tx_context_chain_identifier_cost_base: None,

            claim_account_max_computation_units: None,
            claim_account_storage_bytes_bound: None,

            object_runtime_max_loaded_child_value_size: None,
            max_generic_instantiation_type_nodes_per_function: None,
            max_generic_instantiation_type_nodes_per_module: None,

            bcs_per_input_abstract_unit_cost: None,

            claim_account_max_failed_claims_per_address: None,

            // When adding a new constant, set it to None in the earliest version, like this:
            // new_constant: None,
        };

        cfg.feature_flags.consensus_transaction_ordering = ConsensusTransactionOrdering::ByGasPrice;

        // MoveVM related flags
        {
            cfg.feature_flags
                .disable_invariant_violation_check_in_swap_loc = true;
            cfg.feature_flags.no_extraneous_module_bytes = true;
            cfg.feature_flags.hardened_otw_check = true;
            cfg.feature_flags.rethrow_serialization_type_layout_errors = true;
        }

        // zkLogin related flags
        {
            #[allow(deprecated)]
            {
                cfg.feature_flags.zklogin_max_epoch_upper_bound_delta = Some(30);
            }
        }

        // Historical default: Mysticeti. Kept explicitly to match the
        // serialized form of pre-v14/v19/v24 configs. No runtime behavior
        // depends on this — Starfish is the only consensus protocol.
        #[expect(deprecated)]
        {
            cfg.feature_flags.consensus_choice = ConsensusChoice::MysticetiDeprecated;
        }
        // Use tonic networking for consensus.
        cfg.feature_flags.consensus_network = ConsensusNetwork::Tonic;

        cfg.feature_flags.per_object_congestion_control_mode =
            PerObjectCongestionControlMode::TotalTxCount;

        // Do not allow bridge committee to finalize on mainnet.
        cfg.bridge_should_try_to_finalize_committee = Some(chain != Chain::Mainnet);

        // Devnet
        if chain != Chain::Mainnet && chain != Chain::Testnet {
            cfg.feature_flags.enable_poseidon = true;
            cfg.poseidon_bn254_cost_base = Some(260);
            cfg.poseidon_bn254_cost_per_block = Some(10);

            cfg.feature_flags.enable_group_ops_native_function_msm = true;

            cfg.feature_flags.enable_vdf = true;
            // Set to 30x and 2x the cost of a signature verification for now. This
            // should be updated along with other native crypto functions.
            cfg.vdf_verify_vdf_cost = Some(1500);
            cfg.vdf_hash_to_input_cost = Some(100);

            cfg.feature_flags.passkey_auth = true;
        }

        for cur in 2..=version.0 {
            match cur {
                1 => unreachable!(),
                // version 2 is a new framework version but with no config changes
                2 => {}
                3 => {
                    cfg.feature_flags.relocate_event_module = true;
                }
                4 => {
                    cfg.max_type_to_layout_nodes = Some(512);
                }
                5 => {
                    cfg.feature_flags.protocol_defined_base_fee = true;
                    cfg.base_gas_price = Some(1000);

                    cfg.feature_flags.disallow_new_modules_in_deps_only_packages = true;
                    cfg.feature_flags.convert_type_argument_error = true;
                    cfg.feature_flags.native_charging_v2 = true;

                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        cfg.feature_flags.uncompressed_g1_group_elements = true;
                    }

                    cfg.gas_model_version = Some(2);

                    cfg.poseidon_bn254_cost_per_block = Some(388);

                    cfg.bls12381_bls12381_min_sig_verify_cost_base = Some(44064);
                    cfg.bls12381_bls12381_min_pk_verify_cost_base = Some(49282);
                    cfg.ecdsa_k1_secp256k1_verify_keccak256_cost_base = Some(1470);
                    cfg.ecdsa_k1_secp256k1_verify_sha256_cost_base = Some(1470);
                    cfg.ecdsa_r1_secp256r1_verify_sha256_cost_base = Some(4225);
                    cfg.ecdsa_r1_secp256r1_verify_keccak256_cost_base = Some(4225);
                    cfg.ecvrf_ecvrf_verify_cost_base = Some(4848);
                    cfg.ed25519_ed25519_verify_cost_base = Some(1802);

                    // Manually changed to be "under cost"
                    cfg.ecdsa_r1_ecrecover_keccak256_cost_base = Some(1173);
                    cfg.ecdsa_r1_ecrecover_sha256_cost_base = Some(1173);
                    cfg.ecdsa_k1_ecrecover_keccak256_cost_base = Some(500);
                    cfg.ecdsa_k1_ecrecover_sha256_cost_base = Some(500);

                    cfg.groth16_prepare_verifying_key_bls12381_cost_base = Some(53838);
                    cfg.groth16_prepare_verifying_key_bn254_cost_base = Some(82010);
                    cfg.groth16_verify_groth16_proof_internal_bls12381_cost_base = Some(72090);
                    cfg.groth16_verify_groth16_proof_internal_bls12381_cost_per_public_input =
                        Some(8213);
                    cfg.groth16_verify_groth16_proof_internal_bn254_cost_base = Some(115502);
                    cfg.groth16_verify_groth16_proof_internal_bn254_cost_per_public_input =
                        Some(9484);

                    cfg.hash_keccak256_cost_base = Some(10);
                    cfg.hash_blake2b256_cost_base = Some(10);

                    // group ops
                    cfg.group_ops_bls12381_decode_scalar_cost = Some(7);
                    cfg.group_ops_bls12381_decode_g1_cost = Some(2848);
                    cfg.group_ops_bls12381_decode_g2_cost = Some(3770);
                    cfg.group_ops_bls12381_decode_gt_cost = Some(3068);

                    cfg.group_ops_bls12381_scalar_add_cost = Some(10);
                    cfg.group_ops_bls12381_g1_add_cost = Some(1556);
                    cfg.group_ops_bls12381_g2_add_cost = Some(3048);
                    cfg.group_ops_bls12381_gt_add_cost = Some(188);

                    cfg.group_ops_bls12381_scalar_sub_cost = Some(10);
                    cfg.group_ops_bls12381_g1_sub_cost = Some(1550);
                    cfg.group_ops_bls12381_g2_sub_cost = Some(3019);
                    cfg.group_ops_bls12381_gt_sub_cost = Some(497);

                    cfg.group_ops_bls12381_scalar_mul_cost = Some(11);
                    cfg.group_ops_bls12381_g1_mul_cost = Some(4842);
                    cfg.group_ops_bls12381_g2_mul_cost = Some(9108);
                    cfg.group_ops_bls12381_gt_mul_cost = Some(27490);

                    cfg.group_ops_bls12381_scalar_div_cost = Some(91);
                    cfg.group_ops_bls12381_g1_div_cost = Some(5091);
                    cfg.group_ops_bls12381_g2_div_cost = Some(9206);
                    cfg.group_ops_bls12381_gt_div_cost = Some(27804);

                    cfg.group_ops_bls12381_g1_hash_to_base_cost = Some(2962);
                    cfg.group_ops_bls12381_g2_hash_to_base_cost = Some(8688);

                    cfg.group_ops_bls12381_g1_msm_base_cost = Some(62648);
                    cfg.group_ops_bls12381_g2_msm_base_cost = Some(131192);
                    cfg.group_ops_bls12381_g1_msm_base_cost_per_input = Some(1333);
                    cfg.group_ops_bls12381_g2_msm_base_cost_per_input = Some(3216);

                    cfg.group_ops_bls12381_uncompressed_g1_to_g1_cost = Some(677);
                    cfg.group_ops_bls12381_g1_to_uncompressed_g1_cost = Some(2099);
                    cfg.group_ops_bls12381_uncompressed_g1_sum_base_cost = Some(77);
                    cfg.group_ops_bls12381_uncompressed_g1_sum_cost_per_term = Some(26);
                    cfg.group_ops_bls12381_uncompressed_g1_sum_max_terms = Some(1200);

                    cfg.group_ops_bls12381_pairing_cost = Some(26897);

                    cfg.validator_validate_metadata_cost_base = Some(20000);

                    cfg.max_committee_members_count = Some(50);
                }
                6 => {
                    cfg.max_ptb_value_size = Some(1024 * 1024);
                }
                7 => {
                    // version 7 is a new framework version but with no config
                    // changes
                }
                8 => {
                    cfg.feature_flags.variant_nodes = true;

                    if chain != Chain::Mainnet {
                        // Enable round prober in consensus.
                        cfg.feature_flags.consensus_round_prober = true;
                        // Enable distributed vote scoring.
                        cfg.feature_flags
                            .consensus_distributed_vote_scoring_strategy = true;
                        cfg.feature_flags.consensus_linearize_subdag_v2 = true;
                        // Enable smart ancestor selection for testnet
                        cfg.feature_flags.consensus_smart_ancestor_selection = true;
                        // Enable probing for accepted rounds in round prober for testnet
                        cfg.feature_flags
                            .consensus_round_prober_probe_accepted_rounds = true;
                        // Enable zstd compression for consensus in testnet
                        cfg.feature_flags.consensus_zstd_compression = true;
                        // Assuming a round rate of max 15/sec, then using a gc depth of 60 allow
                        // blocks within a window of ~4 seconds
                        // to be included before be considered garbage collected.
                        cfg.consensus_gc_depth = Some(60);
                    }

                    // Enable min_free_execution_slot for the shared object congestion tracker in
                    // devnet.
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        cfg.feature_flags.congestion_control_min_free_execution_slot = true;
                    }
                }
                9 => {
                    if chain != Chain::Mainnet {
                        // Disable smart ancestor selection in the testnet and devnet.
                        cfg.feature_flags.consensus_smart_ancestor_selection = false;
                    }

                    // Enable zstd compression for consensus
                    cfg.feature_flags.consensus_zstd_compression = true;

                    // Enable passkey in multisig in devnet.
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        cfg.feature_flags.accept_passkey_in_multisig = true;
                    }

                    // this flag is now deprecated because of the bridge removal.
                    cfg.bridge_should_try_to_finalize_committee = None;
                }
                10 => {
                    // Enable min_free_execution_slot for the shared object congestion tracker in
                    // all networks.
                    cfg.feature_flags.congestion_control_min_free_execution_slot = true;

                    // Increase the committee size to 80 on all networks.
                    cfg.max_committee_members_count = Some(80);

                    // Enable round prober in consensus.
                    cfg.feature_flags.consensus_round_prober = true;
                    // Enable probing for accepted rounds in round.
                    cfg.feature_flags
                        .consensus_round_prober_probe_accepted_rounds = true;
                    // Enable distributed vote scoring.
                    cfg.feature_flags
                        .consensus_distributed_vote_scoring_strategy = true;
                    // Enable the new consensus commit rule.
                    cfg.feature_flags.consensus_linearize_subdag_v2 = true;

                    // Enable consensus garbage collection
                    // Assuming a round rate of max 15/sec, then using a gc depth of 60 allow
                    // blocks within a window of ~4 seconds
                    // to be included before be considered garbage collected.
                    cfg.consensus_gc_depth = Some(60);

                    // Enable minimized child object mutation counting.
                    cfg.feature_flags.minimize_child_object_mutations = true;

                    if chain != Chain::Mainnet {
                        // Enable batched block sync in devnet and testnet.
                        cfg.feature_flags.consensus_batched_block_sync = true;
                    }

                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Enable the gas price feedback mechanism (which is used for
                        // transactions cancelled due to shared object congestion) in devnet
                        cfg.feature_flags
                            .congestion_control_gas_price_feedback_mechanism = true;
                    }

                    cfg.feature_flags.validate_identifier_inputs = true;
                    cfg.feature_flags.dependency_linkage_error = true;
                    cfg.feature_flags.additional_multisig_checks = true;
                }
                11 => {
                    // version 11 is a new framework version but with no config
                    // changes
                }
                12 => {
                    // Enable the gas price feedback mechanism for transactions
                    // cancelled due to congestion in all networks
                    cfg.feature_flags
                        .congestion_control_gas_price_feedback_mechanism = true;

                    // Enable normalization of PTB arguments in all networks.
                    cfg.feature_flags.normalize_ptb_arguments = true;
                }
                13 => {
                    // Enable selecting committee based on eligible active validators on all
                    // networks.
                    cfg.feature_flags.select_committee_from_eligible_validators = true;
                    // Enable tracking non-committee eligible active
                    // validators on all networks.
                    cfg.feature_flags.track_non_committee_eligible_validators = true;

                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Enable selecting committee only from active validators that next epoch
                        // version and issued valid AuthorityCapabilities notification in devnet.
                        cfg.feature_flags
                            .select_committee_supporting_next_epoch_version = true;
                    }
                }
                14 => {
                    // Enable batched block sync for mainnet.
                    cfg.feature_flags.consensus_batched_block_sync = true;

                    if chain != Chain::Mainnet {
                        // Enable median-based commit timestamp calculation in consensus and
                        // enforce checkpoint timestamp monotonicity for testnet.
                        cfg.feature_flags
                            .consensus_median_timestamp_with_checkpoint_enforcement = true;
                        // Enable selecting committee only from active validators that support the
                        // next epoch's version and issued valid AuthorityCapabilities notification
                        // in testnet.
                        cfg.feature_flags
                            .select_committee_supporting_next_epoch_version = true;
                    }
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Switch consensus protocol to Starfish in devnet
                        cfg.feature_flags.consensus_choice = ConsensusChoice::Starfish;
                    }
                }
                15 => {
                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        // Enable overshoot of 100 in congestion control. This allows bursts of
                        // shared object transactions up to 10 times the average allowable
                        // load set by `max_accumulated_txn_cost_per_object_in_mysticeti_commit`.
                        cfg.max_congestion_limit_overshoot_per_commit = Some(100);
                    }
                }
                16 => {
                    // Enable selecting committee only from active validators that support the
                    // next epoch's version and issued valid AuthorityCapabilities notification.
                    cfg.feature_flags
                        .select_committee_supporting_next_epoch_version = true;
                    // Enable committing transactions only for traversed headers in Starfish
                    cfg.feature_flags
                        .consensus_commit_transactions_only_for_traversed_headers = true;
                }
                17 => {
                    // Increase the committee size to 100 on all networks.
                    cfg.max_committee_members_count = Some(100);
                }
                18 => {
                    if chain != Chain::Mainnet {
                        // Enable passkey authentication support in testnet.
                        cfg.feature_flags.passkey_auth = true;
                    }
                }
                19 => {
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Enable congestion limit overshoot in the gas price feedback
                        // mechanism on devnet.
                        cfg.feature_flags
                            .congestion_limit_overshoot_in_gas_price_feedback_mechanism = true;
                        // Enable a separate gas price feedback mechanism for transactions using
                        // randomness on devnet.
                        cfg.feature_flags
                            .separate_gas_price_feedback_mechanism_for_randomness = true;
                        // Enable storing metadata in module bytes and then
                        // publishing package metadata in devnet
                        cfg.feature_flags.metadata_in_module_bytes = true;
                        cfg.feature_flags.publish_package_metadata = true;
                        // Enable Move authentication in devnet
                        cfg.feature_flags.enable_move_authentication = true;
                        // Max auth gas budget is in NANOS and an absolute value 0.25 IOTA
                        cfg.max_auth_gas = Some(250_000_000);
                        // Increase the base cost for transfer receive object in devnet, since the
                        // implementation now does check if parent is not an account.
                        cfg.transfer_receive_object_cost_base = Some(100);
                        // Enable adjustment of validator rewards based on score in devnet.
                        cfg.feature_flags.adjust_rewards_by_score = true;
                    }

                    if chain != Chain::Mainnet {
                        // Switch consensus protocol to Starfish in testnet.
                        cfg.feature_flags.consensus_choice = ConsensusChoice::Starfish;

                        // Enable validator score calculation on testnet
                        cfg.feature_flags.calculate_validator_scores = true;
                        cfg.scorer_version = Some(1);
                    }

                    // Change epoch transaction will contain validator scores
                    cfg.feature_flags.pass_validator_scores_to_advance_epoch = true;

                    // Enable passkey authentication support in mainnet
                    cfg.feature_flags.passkey_auth = true;
                }
                20 => {
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Passes the calculated validator scores to advance epoch only on Devnet
                        cfg.feature_flags
                            .pass_calculated_validator_scores_to_advance_epoch = true;
                    }
                }
                21 => {
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Enable fast commit syncer for faster recovery in devnet.
                        cfg.feature_flags.consensus_fast_commit_sync = true;
                    }
                    if chain != Chain::Mainnet {
                        // Enable overshoot of 100 in congestion control on testnet.
                        // This allows bursts of shared-object transactions
                        // up to 10 times the average allowable load set by
                        // `max_accumulated_txn_cost_per_object_in_mysticeti_commit`.
                        cfg.max_congestion_limit_overshoot_per_commit = Some(100);
                        // Enable congestion limit overshoot in the gas price feedback
                        // mechanism on testnet.
                        cfg.feature_flags
                            .congestion_limit_overshoot_in_gas_price_feedback_mechanism = true;
                        // Enable a separate gas price feedback mechanism for transactions using
                        // randomness on testnet.
                        cfg.feature_flags
                            .separate_gas_price_feedback_mechanism_for_randomness = true;
                    }

                    cfg.auth_context_digest_cost_base = Some(30);
                    cfg.auth_context_tx_commands_cost_base = Some(30);
                    cfg.auth_context_tx_commands_cost_per_byte = Some(2);
                    cfg.auth_context_tx_inputs_cost_base = Some(30);
                    cfg.auth_context_tx_inputs_cost_per_byte = Some(2);
                    cfg.auth_context_replace_cost_base = Some(30);
                    cfg.auth_context_replace_cost_per_byte = Some(2);

                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Decrease max_auth_gas to 0.00025 IOTA
                        cfg.max_auth_gas = Some(250_000);
                    }
                }
                22 => {
                    // Enable overshoot of 100 in congestion control on all networks.
                    // This allows bursts of shared-object transactions
                    // up to 10 times the average allowable load set by
                    // `max_accumulated_txn_cost_per_object_in_mysticeti_commit`.
                    cfg.max_congestion_limit_overshoot_per_commit = Some(100);
                    // Enable congestion limit overshoot in the gas price feedback
                    // mechanism on all networks.
                    cfg.feature_flags
                        .congestion_limit_overshoot_in_gas_price_feedback_mechanism = true;
                    // Enable a separate gas price feedback mechanism for transactions using
                    // randomness on all networks.
                    cfg.feature_flags
                        .separate_gas_price_feedback_mechanism_for_randomness = true;

                    if chain != Chain::Mainnet {
                        // Enable storing metadata in module bytes and then
                        // publishing package metadata in testnet
                        cfg.feature_flags.metadata_in_module_bytes = true;
                        cfg.feature_flags.publish_package_metadata = true;
                        // Enable Move authentication in testnet
                        cfg.feature_flags.enable_move_authentication = true;
                        // Max_auth_gas is 0.00025 IOTA
                        cfg.max_auth_gas = Some(250_000);
                        // Increase the base cost for transfer receive object in testnet, since the
                        // implementation now does check if parent is not an account.
                        cfg.transfer_receive_object_cost_base = Some(100);
                    }

                    if chain != Chain::Mainnet {
                        // Enable fast commit syncer for faster recovery on testnet.
                        cfg.feature_flags.consensus_fast_commit_sync = true;
                    }
                }
                23 => {
                    // Enable Move native context (TxContext via native functions) in all networks.
                    cfg.feature_flags.move_native_tx_context = true;
                    cfg.tx_context_fresh_id_cost_base = Some(52);
                    cfg.tx_context_sender_cost_base = Some(30);
                    cfg.tx_context_digest_cost_base = Some(30);
                    cfg.tx_context_epoch_cost_base = Some(30);
                    cfg.tx_context_epoch_timestamp_ms_cost_base = Some(30);
                    cfg.tx_context_sponsor_cost_base = Some(30);
                    cfg.tx_context_rgp_cost_base = Some(30);
                    cfg.tx_context_gas_price_cost_base = Some(30);
                    cfg.tx_context_gas_budget_cost_base = Some(30);
                    cfg.tx_context_ids_created_cost_base = Some(30);
                    cfg.tx_context_replace_cost_base = Some(30);
                }
                24 => {
                    // Switch consensus protocol to Starfish in all networks.
                    cfg.feature_flags.consensus_choice = ConsensusChoice::Starfish;

                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Enable Move-based sponsor account authentication in devnet.
                        cfg.feature_flags.enable_move_authentication_for_sponsor = true;
                    }

                    // Add tx_data_bytes to AuthContext for intent-based signature
                    // verification in account abstraction.
                    cfg.auth_context_tx_data_bytes_cost_base = Some(30);
                    cfg.auth_context_tx_data_bytes_cost_per_byte = Some(2);

                    // Enable additional borrow checks.
                    cfg.feature_flags.additional_borrow_checks = true;
                }
                #[allow(deprecated)]
                25 => {
                    // Deprecate zkLogin related parameters since zkLogin is deprecated and was
                    // never enabled on IOTA.
                    cfg.feature_flags.zklogin_max_epoch_upper_bound_delta = None;
                    cfg.check_zklogin_id_cost_base = None;
                    cfg.check_zklogin_issuer_cost_base = None;
                    cfg.max_jwk_votes_per_validator_per_epoch = None;
                    cfg.max_age_of_jwk_in_epochs = None;
                }
                26 => {
                    // Introduce a module to allow Move code to query protocol
                    // feature flags at runtime.
                }
                27 => {
                    if chain != Chain::Mainnet {
                        // Enable consensus block restrictions on testnet/devnet to bound
                        // header size by committee size.
                        cfg.feature_flags.consensus_block_restrictions = true;
                    }

                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Only sponsor Move authentication is performed pre-consensus in devnet.
                        cfg.feature_flags
                            .pre_consensus_sponsor_only_move_authentication = true;
                    }
                }
                28 => {
                    // AuthenticatorFunctionInfoV1 max BCS size:
                    // package (32) + module_name (128) + function_name (128) = 288 bytes = 9 ×
                    // digest. auth_context_digest_cost_base = 30 for 32 bytes →
                    // 9 × 30 = 270.
                    cfg.auth_context_authenticator_function_info_v1_cost_base = Some(270);

                    // Enable storing metadata in module bytes and then
                    // publishing package metadata in mainnet.
                    cfg.feature_flags.metadata_in_module_bytes = true;
                    cfg.feature_flags.publish_package_metadata = true;
                    // Enable Move authentication in mainnet.
                    cfg.feature_flags.enable_move_authentication = true;
                    // Increase the base cost for transfer receive object in mainnet, since the
                    // implementation now does check if parent is not an account.
                    cfg.transfer_receive_object_cost_base = Some(100);

                    if chain != Chain::Unknown {
                        // max_auth_gas is 0.00002 IOTA in testnet and mainnet.
                        cfg.max_auth_gas = Some(20_000);
                    }

                    if chain != Chain::Mainnet {
                        // Enable Move-based sponsor account authentication in testnet.
                        cfg.feature_flags.enable_move_authentication_for_sponsor = true;
                        // Only sponsor Move authentication is performed pre-consensus in testnet.
                        cfg.feature_flags
                            .pre_consensus_sponsor_only_move_authentication = true;
                    }
                }
                29 => {
                    // Keep advancing the random beacon DKG state machine on every commit
                    // while it is still pending so DKG resolves from persisted state
                    // (completing, or failing once the timeout round passes) even with no
                    // fresh inbound traffic -- e.g. after a validator restart -- instead of
                    // staying pending forever and blocking epoch close.
                    cfg.feature_flags.always_advance_dkg_to_resolution = true;

                    // Enable median-based commit timestamp calculation in consensus and
                    // enforce checkpoint timestamp monotonicity for mainnet.
                    cfg.feature_flags
                        .consensus_median_timestamp_with_checkpoint_enforcement = true;

                    // Enable fast commit syncer for faster recovery on all networks.
                    cfg.feature_flags.consensus_fast_commit_sync = true;
                    // Enable consensus block restrictions on all networks to bound
                    // header size by committee size and garbage-collect the block
                    // manager.
                    cfg.feature_flags.consensus_block_restrictions = true;
                }
                30 => {
                    // Extend the protocol_config framework module with
                    // `get_attr<T>`, a generic native that lets Move code
                    // read any numeric or boolean protocol parameter by name,
                    // returning T directly and aborting on error.
                    // Also expose `is_feature_enabled` and `get_attr<T>` to
                    // iota_system via a new iota_system::protocol_config
                    // module.
                }
                31 => {
                    cfg.feature_flags.validator_metadata_verify_v2 = true;

                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        // Amortize the minimum checkpoint interval over a sliding
                        // window so the checkpoint rate holds at the ceiling.
                        cfg.checkpoint_rate_window_size = Some(20);
                        // Publish package metadata with the module metadata stored as a
                        // dynamic field.
                        cfg.feature_flags
                            .package_metadata_with_dynamic_module_metadata = true;
                        // Enable the optimistic commit rule (StarfishSpeed) in
                        // Starfish consensus.
                        cfg.feature_flags.consensus_starfish_speed = true;
                    }

                    cfg.feature_flags.report_move_authentication_error = true;
                }
                32 => {
                    // Identical to the genesis SystemParametersV1 values on
                    // all existing networks; enforcement moves from on-chain
                    // state to the protocol config.
                    cfg.min_validator_count = Some(4);
                    cfg.max_validator_count = Some(150);
                    cfg.min_validator_joining_stake = Some(2_000_000_000_000_000);
                    cfg.validator_low_stake_threshold = Some(1_500_000_000_000_000);
                    cfg.validator_very_low_stake_threshold = Some(1_000_000_000_000_000);
                    cfg.validator_low_stake_grace_period = Some(7);

                    // Enable Move-based sponsor account authentication in mainnet.
                    cfg.feature_flags.enable_move_authentication_for_sponsor = true;
                    // Only sponsor Move authentication is performed pre-consensus in mainnet.
                    cfg.feature_flags
                        .pre_consensus_sponsor_only_move_authentication = true;

                    if chain != Chain::Mainnet {
                        // Enable the optimistic commit rule (StarfishSpeed) in
                        // Starfish consensus.
                        cfg.feature_flags.consensus_starfish_speed = true;
                        // Amortize the minimum checkpoint interval over a sliding
                        // window so the checkpoint rate holds at the ceiling.
                        cfg.checkpoint_rate_window_size = Some(20);
                        // Publish package metadata with the module metadata stored as a
                        // dynamic field.
                        cfg.feature_flags
                            .package_metadata_with_dynamic_module_metadata = true;
                    }

                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        // Enable the redesigned leader schedule: sliding-window
                        // reputation scoring and absolute-score bad-node
                        // selection.
                        cfg.feature_flags
                            .consensus_enable_sliding_window_leader_schedule = true;
                        cfg.feature_flags
                            .consensus_enable_absolute_score_leader_schedule = true;
                        // Enable the P-COOL flow: transactions skip
                        // pre-consensus certification and owned-object locking,
                        // and conflicts are resolved after consensus.
                        cfg.feature_flags.enable_pcool_flow = true;
                    }
                }
                33 => {
                    // Amortize the minimum checkpoint interval over a sliding
                    // window so the checkpoint rate holds at the ceiling.
                    cfg.checkpoint_rate_window_size = Some(20);
                    // Enable the redesigned leader schedule: sliding-window
                    // reputation scoring and absolute-score bad-node
                    // selection.
                    if chain != Chain::Mainnet {
                        cfg.feature_flags
                            .consensus_enable_sliding_window_leader_schedule = true;
                        cfg.feature_flags
                            .consensus_enable_absolute_score_leader_schedule = true;
                    }
                }
                34 => {
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Misbehavior reports carry a dedicated counter for
                        // invalid bundle parts, previously folded into the
                        // unprovable block-fault counter.
                        cfg.scorer_version = Some(2);
                    }
                    // Stop locking immutable objects in post-consensus conflict
                    // resolution. Set on all chains; inert where the P-COOL flow
                    // is off.
                    cfg.feature_flags.pcool_skip_immutable_object_locks = true;

                    if chain == Chain::Mainnet {
                        // Disable Move-based sponsor account authentication.
                        cfg.feature_flags.enable_move_authentication_for_sponsor = false;
                        // The pre-consensus sponsor-only flag requires
                        // `enable_move_authentication_for_sponsor`, so clear it too.
                        cfg.feature_flags
                            .pre_consensus_sponsor_only_move_authentication = false;
                    }
                }
                35 => {
                    // Scale the PTB value size limit by the value's type.
                    cfg.feature_flags.max_ptb_value_size_v2 = true;
                    // Let system objects grow past the per-object size bound.
                    cfg.feature_flags.allow_unbounded_system_objects = true;

                    // Enable the optimistic commit rule (StarfishSpeed) in
                    // Starfish consensus.
                    cfg.feature_flags.consensus_starfish_speed = true;

                    // Post-consensus validation meters published packages with
                    // the limits below instead of each validator's own
                    // `VerifierSigningConfig`. The values are that config's
                    // defaults, so a validator that leaves it alone reaches
                    // the same result at admission and post-consensus. Set on
                    // all chains; inert where the P-COOL flow is off.
                    cfg.max_verifier_meter_ticks_per_function = Some(2_200_000);
                    cfg.max_meter_ticks_per_module = Some(2_200_000);
                    cfg.max_meter_ticks_per_package = Some(2_200_000);
                    cfg.max_meter_ticks_regex_reference_safety = Some(2_200_000);
                    cfg.feature_flags.pcool_verifier_limits_from_protocol_config = true;
                    // Publish package metadata with the module metadata stored as a
                    // dynamic field.
                    cfg.feature_flags
                        .package_metadata_with_dynamic_module_metadata = true;
                    // Enable the redesigned leader schedule: sliding-window
                    // reputation scoring and absolute-score bad-node
                    // selection.
                    cfg.feature_flags
                        .consensus_enable_sliding_window_leader_schedule = true;
                    cfg.feature_flags
                        .consensus_enable_absolute_score_leader_schedule = true;

                    // Enable Move-based sponsor account authentication on all
                    // networks.
                    cfg.feature_flags.enable_move_authentication_for_sponsor = true;
                    // Run every `MoveAuthenticator` pre-consensus again, not
                    // just the sponsor's, on all networks.
                    cfg.feature_flags
                        .pre_consensus_sponsor_only_move_authentication = false;
                }
                36 => {
                    // No immutable account object can authenticate a sender or
                    // a sponsor.
                    cfg.feature_flags.reject_immutable_account_objects = true;
                }
                37 => {
                    // Refuse object versions in, or right below, the range
                    // assigned to canceled transactions before any object is
                    // loaded, by consulting the transaction bytes only.
                    cfg.feature_flags.validate_input_object_versions = true;
                    cfg.feature_flags.disallow_self_identifier = true;
                    cfg.max_move_enum_variants = Some(move_core_types::VARIANT_COUNT_MAX);
                    // Apply the package deny list to the package that holds a
                    // `MoveAuthenticator`'s authenticate function.
                    cfg.feature_flags.deny_authenticator_packages = true;
                    // Require a published module header to carry the canonical
                    // encoding of its binary format version.
                    cfg.feature_flags.check_canonical_module_version_header = true;
                    // An authenticate function cannot read randomness, so the
                    // randomness state object is refused as an authenticator
                    // input instead of scheduling the transaction as
                    // randomness-using for nothing.
                    cfg.feature_flags.disallow_randomness_in_move_authenticator = true;
                    // Traverse the module graph when checking for cyclic
                    // dependencies.
                    cfg.feature_flags.check_cyclic_dependencies = true;
                }
                38 => {
                    // A system package is published by the network, not by a
                    // user, so the user-package bound was never meant to apply
                    // to it: an existing system package is already exempt when
                    // it is upgraded at an epoch change, and only a first
                    // publish (genesis, or a newly added system package) is
                    // checked against it.
                    cfg.max_move_system_package_size = Some(200 * 1024);
                    // An immutable account object cannot authenticate anything
                    // since version 36, so stop creating new ones.
                    cfg.feature_flags.reject_immutable_account_creation = true;

                    cfg.feature_flags.validate_ptb_argument_indices = true;
                }
                39 => {
                    // Keep random beacon DKG running after its timeout round, so
                    // randomness is enabled again mid-epoch if DKG completes late.
                    if chain != Chain::Mainnet {
                        cfg.feature_flags.allow_dkg_completion_after_timeout = true;
                    }

                    cfg.feature_flags.consensus_dedup_only_recorded_messages = true;

                    // Raise the minimum validator joining stake to 6M IOTA, the low
                    // stake threshold to 5.5M IOTA and the very low stake threshold to
                    // 5M IOTA on all chains.
                    cfg.min_validator_joining_stake = Some(6_000_000_000_000_000);
                    cfg.validator_low_stake_threshold = Some(5_500_000_000_000_000);
                    cfg.validator_very_low_stake_threshold = Some(5_000_000_000_000_000);

                    // Reject a multisig whose committee mixes Ed25519 with other key
                    // schemes unless every committee member has signed.
                    cfg.feature_flags
                        .reject_partially_signed_mixed_ed25519_multisig = true;

                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        // Post-consensus validation reads object state as of
                        // 4 commits below the one it validates.
                        cfg.pcool_deterministic_validation_horizon_distance = Some(4);
                        // Mirror the governed deny rules into the on-chain
                        // object in chunks of at most 1000 entries.
                        cfg.deny_rule_update_max_entries_per_tx = Some(1000);
                    }

                    // Reject Groth16 verifying keys whose size does not match the
                    // number of public inputs before deserializing them.
                    cfg.feature_flags.limit_groth16_pvk_inputs = true;
                    cfg.feature_flags.check_groth16_pvk_length = true;

                    // At execution too, not only at signing: reject the
                    // deprecated global storage instructions and non-empty
                    // `acquires` lists when deserializing a module, and verify
                    // modules without the acquires pass and with vector element
                    // borrows checked by the call rule.
                    cfg.feature_flags.deprecate_global_storage_ops = true;
                }
                40 => {
                    // Post-consensus validation meters the instantiation-loop
                    // check and caps its graph with these values, which signing
                    // also uses.
                    cfg.feature_flags.meter_instantiation_loops = true;
                    cfg.max_instantiation_loop_graph_edges = Some(100_000);

                    // Make the packages named by a `MoveAuthenticator`'s type
                    // arguments inputs of that authenticator.
                    cfg.feature_flags
                        .move_authenticator_type_arg_packages_as_inputs = true;

                    // Limit the struct, enum and vector values in Move-call
                    // arguments.
                    cfg.max_move_call_argument_nodes = Some(2_097_152);
                    cfg.max_move_call_argument_nodes_total = Some(16_777_216);

                    // Reject `<SELF>` as an identifier in transactions, at
                    // signing, after consensus and in block verification.
                    cfg.feature_flags.disallow_self_identifier_in_transactions = true;

                    // Update the gas model version.
                    cfg.gas_model_version = Some(3);

                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        // Validators attest the user transactions they propose,
                        // and the checkpoint summary certifies the verdicts.
                        cfg.feature_flags.enable_validator_attestation = true;
                        cfg.checkpoint_summary_version_specific_data = Some(2);
                    }
                }
                41 => {
                    // Commit a block's transactions once its header is
                    // traversed, also when their acknowledgment quorum came
                    // first.
                    if chain != Chain::Mainnet {
                        cfg.feature_flags
                            .consensus_commit_transactions_once_traversed = true;
                    }

                    // `ecdsa_r1::secp256r1_ecrecover` rejects a signature
                    // whose restored x-coordinate is not below the field
                    // modulus.
                    cfg.feature_flags.secp256r1_ecrecover_checks_x_below_p = true;

                    if chain != Chain::Mainnet && chain != Chain::Testnet {
                        // A programmable transaction may carry a transaction
                        // dependency input.
                        cfg.feature_flags.enable_transaction_dependencies = true;
                        // Raise max_auth_gas to 0.001 IOTA, the minimum transaction
                        // cost at a gas price of 1000.
                        cfg.max_auth_gas = Some(1_000_000);

                        // Ten minutes at devnet's 20 commits a second.
                        cfg.attestation_freshness_window_commits = Some(12_000);

                        // Cuts an attestor off after 25 to 100 refuted
                        // attestations per epoch at the current `max_auth_gas`;
                        // after as few as one until version 42, while a gas
                        // owner that authorized the transaction pays for it.
                        cfg.attestation_max_refuted_units_squared = Some(100_000_000);
                    }
                }
                42 => {
                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // Enable built-in Move authenticators in devnet.
                        cfg.feature_flags.enable_builtin_move_authenticators = true;
                        // Enable creating smart accounts in devnet only.
                        cfg.feature_flags.enable_smart_accounts = true;

                        // Reject plain signatures for the addresses claims make
                        // explicit.
                        cfg.feature_flags
                            .reject_plain_signatures_for_explicit_accounts = true;

                        // Gaps of 60 or more rounds without a committed header
                        // count in full as absences.
                        cfg.scorer_version = Some(3);
                        cfg.consensus_absent_rounds_min_gap = Some(60);

                        // Accept ClaimAccount in devnet, with the bounds on a
                        // claim's cost, so a claim cannot run out of gas at any
                        // admissible gas price or key size.
                        cfg.claim_account_max_computation_units = Some(5_000);
                        cfg.claim_account_storage_bytes_bound = Some(2_000);
                        cfg.feature_flags.enable_claim_account_transaction = true;
                    }

                    if chain != Chain::Mainnet {
                        // The P-COOL flow, with the horizon distance and the
                        // deny rule chunk size devnet uses.
                        cfg.feature_flags.enable_pcool_flow = true;
                        cfg.pcool_deterministic_validation_horizon_distance = Some(4);
                        cfg.deny_rule_update_max_entries_per_tx = Some(1000);

                        // Validators attest the user transactions they propose,
                        // and the checkpoint summary certifies the verdicts.
                        cfg.feature_flags.enable_validator_attestation = true;
                        cfg.checkpoint_summary_version_specific_data = Some(2);

                        // Post-consensus validation meters the packages an
                        // attested transaction publishes.
                        cfg.feature_flags.meter_packages_of_attested_transactions = true;

                        // Raise max_auth_gas to 0.001 IOTA, the minimum
                        // transaction cost at a gas price of 1000.
                        cfg.max_auth_gas = Some(1_000_000);

                        // The penalty cuts an attestor off after no more than
                        // 100 refuted attestations per epoch at the current
                        // `max_auth_gas`.
                        cfg.attestation_freshness_window_commits = Some(12_000);
                        cfg.attestation_max_refuted_units_squared = Some(100_000_000);

                        // A refuted attestation charges nobody, also when the
                        // gas owner authorized the transaction.
                        cfg.feature_flags.refuted_attestation_charges_nobody = true;

                        // The cut for refuted attestations reaches the reward
                        // only when rewards follow the scores. In testnet
                        // `pass_calculated_validator_scores_to_advance_epoch`
                        // stays off, so every score is the maximum before the
                        // cut and nothing else lowers a reward.
                        cfg.feature_flags.adjust_rewards_by_score = true;
                    }

                    // The signature check of the built-in Move authenticators: a base
                    // and a cost per signature byte before decoding, then a cost per
                    // signature carried, by its scheme.
                    cfg.public_key_verify_builtin_authenticator_signature_impl_cost_base =
                        Some(500);
                    cfg.public_key_verify_builtin_authenticator_signature_impl_cost_per_byte =
                        Some(1);
                    cfg.public_key_verify_builtin_authenticator_signature_impl_ed25519_cost =
                        Some(2_600);
                    cfg.public_key_verify_builtin_authenticator_signature_impl_secp256k1_cost =
                        Some(2_100);
                    cfg.public_key_verify_builtin_authenticator_signature_impl_secp256r1_cost =
                        Some(4_900);
                    cfg.public_key_verify_builtin_authenticator_signature_impl_passkey_cost =
                        Some(5_000);

                    cfg.ed25519_ed25519_validate_pubkey_cost_base = Some(170);
                    cfg.ecdsa_k1_secp256k1_validate_pubkey_cost_base = Some(176);
                    cfg.ecdsa_r1_secp256r1_validate_pubkey_cost_base = Some(325);
                    cfg.multisig_multisig_validate_pubkey_cost_base = Some(72);
                    cfg.public_key_to_iota_address_impl_cost_base = Some(341);
                    cfg.public_key_verify_personal_message_signature_impl_cost_base = Some(4225);
                    cfg.public_key_verify_personal_message_signature_impl_msg_cost_per_byte =
                        Some(2);
                    cfg.public_key_verify_personal_message_signature_impl_sig_cost_per_byte =
                        Some(2);
                    cfg.tx_context_chain_identifier_cost_base = Some(30);
                    cfg.tx_context_tx_nonce_cost_base = Some(30);
                    cfg.smart_account_builtin_authenticator_key_proof_message_cost_base = Some(52);

                    // Commit a block's transactions once its header is
                    // traversed, also when their acknowledgment quorum came
                    // first.
                    cfg.feature_flags
                        .consensus_commit_transactions_once_traversed = true;

                    cfg.object_runtime_max_loaded_child_value_size = Some(5_000_000);

                    cfg.max_generic_instantiation_type_nodes_per_function = Some(10_000);
                    cfg.max_generic_instantiation_type_nodes_per_module = Some(500_000);
                    cfg.binary_enum_defs = Some(200);
                    cfg.binary_enum_def_instantiations = Some(100);

                    // Reject secp256r1 public keys in the SEC1 compact
                    // encoding.
                    cfg.feature_flags.secp256r1_strict_public_keys = true;

                    // Charge bcs::to_bytes for the size of its input.
                    cfg.bcs_per_input_abstract_unit_cost = Some(20);

                    cfg.feature_flags.type_layout_cache_v2 = true;
                }
                43 => {
                    if chain != Chain::Mainnet {
                        // Enable built-in Move authenticators and creating
                        // SmartAccounts in testnet.
                        cfg.feature_flags.enable_builtin_move_authenticators = true;
                        cfg.feature_flags.enable_smart_accounts = true;

                        // Reject plain signatures for the addresses claims make
                        // explicit.
                        cfg.feature_flags
                            .reject_plain_signatures_for_explicit_accounts = true;

                        // Accept ClaimAccount in testnet, with the same bounds on
                        // a claim's cost as devnet.
                        cfg.claim_account_max_computation_units = Some(5_000);
                        cfg.claim_account_storage_bytes_bound = Some(2_000);
                        cfg.feature_flags.enable_claim_account_transaction = true;
                    }
                }
                44 => {
                    if chain != Chain::Mainnet {
                        // When the judge's re-run passes, the gas owner pays
                        // for it too.
                        cfg.feature_flags.charge_gas_owner_for_judge_rerun = true;
                    }

                    // Keep random beacon DKG running after its timeout round, so
                    // randomness is enabled again mid-epoch if DKG completes late.
                    cfg.feature_flags.allow_dkg_completion_after_timeout = true;

                    if chain != Chain::Testnet && chain != Chain::Mainnet {
                        // One execution worker per CPU of a reference machine.
                        cfg.max_concurrent_execution_workers = Some(24);
                        // Excluded by execution-worker congestion control.
                        cfg.feature_flags
                            .separate_gas_price_feedback_mechanism_for_randomness = false;
                        // The limit can cancel a claim, and the address of a
                        // failed claim can be claimed again in the same epoch.
                        cfg.claim_account_max_failed_claims_per_address = Some(10);
                    }
                }
                // Use this template when making changes:
                //
                //     // modify an existing constant.
                //     move_binary_format_version: Some(7),
                //
                //     // Add a new constant (which is set to None in prior versions).
                //     new_constant: Some(new_value),
                //
                //     // Remove a constant (ensure that it is never accessed during this version).
                //     max_move_object_size: None,
                _ => panic!("unsupported version {version:?}"),
            }
        }
        cfg
    }

    // Extract the bytecode verifier config from this protocol config.
    // If used during signing, `signing_limits` should be set.
    // The third limit configures`sanity_check_with_regex_reference_safety`,
    // which runs the new regex-based reference safety check to check that it is
    // strictly more permissive than the current implementation.
    pub fn verifier_config(&self, signing_limits: Option<(usize, usize, usize)>) -> VerifierConfig {
        let (
            max_back_edges_per_function,
            max_back_edges_per_module,
            sanity_check_with_regex_reference_safety,
        ) = if let Some((
            max_back_edges_per_function,
            max_back_edges_per_module,
            sanity_check_with_regex_reference_safety,
        )) = signing_limits
        {
            (
                Some(max_back_edges_per_function),
                Some(max_back_edges_per_module),
                Some(sanity_check_with_regex_reference_safety),
            )
        } else {
            (None, None, None)
        };

        let additional_borrow_checks = if signing_limits.is_some() {
            // Always apply additional borrow checks during signing regardless of
            // protocol version, to prevent accepting potentially unsafe bytecode.
            true
        } else {
            self.additional_borrow_checks()
        };
        let deprecate_global_storage_ops = if signing_limits.is_some() {
            // Always on during signing, regardless of protocol version: reject
            // the deprecated global storage instructions, skip the acquires
            // pass and check vector element borrows with the call rule.
            true
        } else {
            self.deprecate_global_storage_ops()
        };

        // Far above the largest instantiation-loop graph in the system packages
        // and examples.
        const MAX_INSTANTIATION_LOOP_GRAPH_EDGES_AT_SIGNING: usize = 100_000;

        // Applied with the signing limits only: execution verifies without a
        // meter. Both fail with PROGRAM_TOO_COMPLEX, which signing rejects.
        // Post-consensus validation takes them from the protocol config, see
        // `post_consensus_verifier_config`.
        let (meter_instantiation_loops, max_instantiation_loop_graph_edges) =
            if signing_limits.is_some() {
                (true, Some(MAX_INSTANTIATION_LOOP_GRAPH_EDGES_AT_SIGNING))
            } else {
                (false, None)
            };

        VerifierConfig {
            max_loop_depth: Some(self.max_loop_depth() as usize),
            max_generic_instantiation_length: Some(self.max_generic_instantiation_length() as usize),
            max_function_parameters: Some(self.max_function_parameters() as usize),
            max_basic_blocks: Some(self.max_basic_blocks() as usize),
            max_value_stack_size: self.max_value_stack_size() as usize,
            max_type_nodes: Some(self.max_type_nodes() as usize),
            max_push_size: Some(self.max_push_size() as usize),
            max_dependency_depth: Some(self.max_dependency_depth() as usize),
            max_fields_in_struct: Some(self.max_fields_in_struct() as usize),
            max_function_definitions: Some(self.max_function_definitions() as usize),
            max_data_definitions: Some(self.max_struct_definitions() as usize),
            max_constant_vector_len: Some(self.max_move_vector_len()),
            max_back_edges_per_function,
            max_back_edges_per_module,
            max_basic_blocks_in_script: None,
            max_identifier_len: self.max_move_identifier_len_as_option(), /* Before protocol
                                                                           * version 9, there was
                                                                           * no limit */
            disallow_self_identifier: self.feature_flags.disallow_self_identifier,
            bytecode_version: self.move_binary_format_version(),
            max_variants_in_enum: self.max_move_enum_variants_as_option(),
            additional_borrow_checks,
            sanity_check_with_regex_reference_safety: sanity_check_with_regex_reference_safety
                .map(|limit| limit as u128),
            check_cyclic_dependencies: self.feature_flags.check_cyclic_dependencies,
            meter_instantiation_loops,
            max_instantiation_loop_graph_edges,
            deprecate_global_storage_ops,
            max_generic_instantiation_type_nodes_per_function: self
                .max_generic_instantiation_type_nodes_per_function_as_option()
                .map(|v| v as usize),
            max_generic_instantiation_type_nodes_per_module: self
                .max_generic_instantiation_type_nodes_per_module_as_option()
                .map(|v| v as usize),
        }
    }

    /// The bytecode verifier config for post-consensus validation: the
    /// protocol's sign-time limits, with `deprecate_global_storage_ops`, the
    /// instantiation-loop graph edge limit and the metering of that check
    /// taken from the protocol config rather than set as at signing.
    ///
    /// # Panics
    ///
    /// Panics before protocol version 35, which has no
    /// `max_meter_ticks_regex_reference_safety`.
    pub fn post_consensus_verifier_config(&self) -> VerifierConfig {
        // Before protocol version 40, the check is metered and capped at
        // 100,000 edges, the values signing used then.
        let (meter_instantiation_loops, max_instantiation_loop_graph_edges) =
            if self.version < ProtocolVersion::new(40) {
                (true, Some(100_000))
            } else {
                (
                    self.meter_instantiation_loops(),
                    self.max_instantiation_loop_graph_edges_as_option()
                        .map(|edges| edges as usize),
                )
            };
        VerifierConfig {
            deprecate_global_storage_ops: self.deprecate_global_storage_ops(),
            meter_instantiation_loops,
            max_instantiation_loop_graph_edges,
            ..self.verifier_config(Some(self.verifier_signing_limits()))
        }
    }

    /// The sign-time verifier limits as protocol parameters, in the shape
    /// `verifier_config` takes: back edges per function, back edges per module,
    /// and the meter limit of the regex-based reference safety check.
    /// `VerifierSigningConfig::limits_for_signing` is the validator-local
    /// counterpart. Defined from protocol version 35, which sets
    /// `max_meter_ticks_regex_reference_safety`.
    pub fn verifier_signing_limits(&self) -> (usize, usize, usize) {
        (
            self.max_back_edges_per_function() as usize,
            self.max_back_edges_per_module() as usize,
            self.max_meter_ticks_regex_reference_safety() as usize,
        )
    }

    /// The meter limits for verifying the packages a transaction publishes, as
    /// protocol parameters. `VerifierSigningConfig::meter_config_for_signing`
    /// is the validator-local counterpart.
    pub fn meter_config(&self) -> MeterConfig {
        MeterConfig {
            max_per_fun_meter_units: Some(self.max_verifier_meter_ticks_per_function() as u128),
            max_per_mod_meter_units: Some(self.max_meter_ticks_per_module() as u128),
            max_per_pkg_meter_units: Some(self.max_meter_ticks_per_package() as u128),
        }
    }

    /// Override one or more settings in the config, for testing.
    /// This must be called at the beginning of the test, before
    /// get_for_(min|max)_version is called, since those functions cache
    /// their return value.
    pub fn apply_overrides_for_testing(
        override_fn: impl Fn(ProtocolVersion, Self) -> Self + Send + Sync + 'static,
    ) -> OverrideGuard {
        CONFIG_OVERRIDE.with(|ovr| {
            let mut cur = ovr.borrow_mut();
            assert!(cur.is_none(), "config override already present");
            *cur = Some(Box::new(override_fn));
            OverrideGuard
        })
    }

    /// Apply the overrides from [`Self::apply_base_overrides_for_testing`] and
    /// then the one from [`Self::apply_overrides_for_testing`].
    fn apply_test_overrides(version: ProtocolVersion, mut ret: Self) -> Self {
        // Copy the list so that the lock is not held while the overrides run.
        let base_overrides = BASE_CONFIG_OVERRIDES
            .lock()
            .expect("no thread panics while holding the base override list")
            .clone();
        for override_fn in base_overrides {
            ret = override_fn(version, ret);
        }

        CONFIG_OVERRIDE.with(|ovr| {
            if let Some(override_fn) = &*ovr.borrow() {
                warn!(
                    "overriding ProtocolConfig settings with custom settings (you should not see this log outside of tests)"
                );
                override_fn(version, ret)
            } else {
                ret
            }
        })
    }

    /// Install an override that applies before the one from
    /// [`Self::apply_overrides_for_testing`], so that one can replace values
    /// set here. Unlike that one, it applies on every thread of the process.
    /// Base overrides stack and apply in the order they were installed. Each
    /// is removed when its guard is dropped.
    pub fn apply_base_overrides_for_testing(
        override_fn: impl Fn(ProtocolVersion, Self) -> Self + Send + Sync + 'static,
    ) -> BaseOverrideGuard {
        info!("installing base ProtocolConfig override for testing");
        let override_fn: Arc<OverrideFn> = Arc::new(override_fn);
        BASE_CONFIG_OVERRIDES
            .lock()
            .expect("no thread panics while holding the base override list")
            .push(override_fn.clone());
        BaseOverrideGuard { override_fn }
    }
}

// Setters for tests.
// This is only needed for feature_flags. Please suffix each setter with
// `_for_testing`. Non-feature_flags should already have test setters defined
// through macros.
impl ProtocolConfig {
    pub fn set_per_object_congestion_control_mode_for_testing(
        &mut self,
        val: PerObjectCongestionControlMode,
    ) {
        self.feature_flags.per_object_congestion_control_mode = val;
    }

    pub fn set_passkey_auth_for_testing(&mut self, val: bool) {
        self.feature_flags.passkey_auth = val
    }

    pub fn set_disallow_new_modules_in_deps_only_packages_for_testing(&mut self, val: bool) {
        self.feature_flags
            .disallow_new_modules_in_deps_only_packages = val;
    }

    pub fn set_check_canonical_module_version_header_for_testing(&mut self, val: bool) {
        self.feature_flags.check_canonical_module_version_header = val;
    }

    pub fn set_deprecate_global_storage_ops_for_testing(&mut self, val: bool) {
        self.feature_flags.deprecate_global_storage_ops = val;
    }

    pub fn set_meter_instantiation_loops_for_testing(&mut self, val: bool) {
        self.feature_flags.meter_instantiation_loops = val;
    }

    pub fn set_gc_depth_for_testing(&mut self, val: u32) {
        self.consensus_gc_depth = Some(val);
    }

    pub fn set_accept_passkey_in_multisig_for_testing(&mut self, val: bool) {
        self.feature_flags.accept_passkey_in_multisig = val;
    }

    pub fn set_congestion_control_min_free_execution_slot_for_testing(&mut self, val: bool) {
        self.feature_flags
            .congestion_control_min_free_execution_slot = val;
    }

    pub fn set_congestion_control_gas_price_feedback_mechanism_for_testing(&mut self, val: bool) {
        self.feature_flags
            .congestion_control_gas_price_feedback_mechanism = val;
    }

    pub fn set_select_committee_from_eligible_validators_for_testing(&mut self, val: bool) {
        self.feature_flags.select_committee_from_eligible_validators = val;
    }

    pub fn set_track_non_committee_eligible_validators_for_testing(&mut self, val: bool) {
        self.feature_flags.track_non_committee_eligible_validators = val;
    }

    pub fn set_select_committee_supporting_next_epoch_version(&mut self, val: bool) {
        self.feature_flags
            .select_committee_supporting_next_epoch_version = val;
    }

    pub fn set_consensus_commit_transactions_once_traversed_for_testing(&mut self, val: bool) {
        self.feature_flags
            .consensus_commit_transactions_once_traversed = val;
    }

    pub fn set_congestion_limit_overshoot_in_gas_price_feedback_mechanism_for_testing(
        &mut self,
        val: bool,
    ) {
        self.feature_flags
            .congestion_limit_overshoot_in_gas_price_feedback_mechanism = val;
    }

    pub fn set_separate_gas_price_feedback_mechanism_for_randomness_for_testing(
        &mut self,
        val: bool,
    ) {
        self.feature_flags
            .separate_gas_price_feedback_mechanism_for_randomness = val;
    }

    pub fn set_metadata_in_module_bytes_for_testing(&mut self, val: bool) {
        self.feature_flags.metadata_in_module_bytes = val;
    }

    pub fn set_publish_package_metadata_for_testing(&mut self, val: bool) {
        self.feature_flags.publish_package_metadata = val;
    }

    /// Turning Move authentication off also turns off reporting Move
    /// authentication errors, validator attestation, the built-in
    /// authenticators and SmartAccounts, which require it.
    pub fn set_enable_move_authentication_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_move_authentication = val;
        if !val {
            self.set_report_move_authentication_error_for_testing(false);
            self.set_enable_validator_attestation_for_testing(false);
            self.set_enable_builtin_move_authenticators_for_testing(false);
            self.set_enable_smart_accounts_for_testing(false);
        }
    }

    pub fn set_enable_move_authentication_for_sponsor_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_move_authentication_for_sponsor = val;
    }

    pub fn set_pre_consensus_sponsor_only_move_authentication_for_testing(&mut self, val: bool) {
        self.feature_flags
            .pre_consensus_sponsor_only_move_authentication = val;
    }

    pub fn set_always_advance_dkg_to_resolution_for_testing(&mut self, val: bool) {
        self.feature_flags.always_advance_dkg_to_resolution = val;
    }

    pub fn set_enable_transaction_dependencies_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_transaction_dependencies = val;
    }

    pub fn set_report_pending_transaction_dependency_error_for_testing(&mut self, val: bool) {
        self.feature_flags
            .report_pending_transaction_dependency_error = val;
    }

    /// Turning the flow on also turns on the flags it requires, turns off
    /// `pre_consensus_sponsor_only_move_authentication`, which it excludes, and
    /// fills in the settings it requires when unset, whatever the version.
    /// Turning the flow off also turns validator attestation, `ClaimAccount`
    /// and execution-worker congestion control off, since none of them can
    /// run without the flow.
    pub fn set_enable_pcool_flow_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_pcool_flow = val;
        if val {
            self.feature_flags
                .pre_consensus_sponsor_only_move_authentication = false;
            // Post-consensus validation reads this budget; versions before 35
            // leave it unset.
            self.max_meter_ticks_regex_reference_safety
                .get_or_insert(2_200_000);
            self.feature_flags.consensus_dedup_only_recorded_messages = true;
            self.pcool_deterministic_validation_horizon_distance
                .get_or_insert(4);
            self.deny_rule_update_max_entries_per_tx.get_or_insert(1000);
        } else {
            self.set_enable_validator_attestation_for_testing(false);
            self.set_enable_claim_account_transaction_for_testing(false);
            self.max_concurrent_execution_workers = None;
        }
    }

    pub fn set_reject_immutable_account_objects_for_testing(&mut self, val: bool) {
        self.feature_flags.reject_immutable_account_objects = val;
    }

    pub fn set_reject_immutable_account_creation_for_testing(&mut self, val: bool) {
        self.feature_flags.reject_immutable_account_creation = val;
    }

    pub fn set_validate_input_object_versions_for_testing(&mut self, val: bool) {
        self.feature_flags.validate_input_object_versions = val;
    }

    pub fn set_disallow_randomness_in_move_authenticator_for_testing(&mut self, val: bool) {
        self.feature_flags.disallow_randomness_in_move_authenticator = val;
    }

    pub fn set_move_authenticator_type_arg_packages_as_inputs_for_testing(&mut self, val: bool) {
        self.feature_flags
            .move_authenticator_type_arg_packages_as_inputs = val;
    }

    pub fn set_disallow_self_identifier_in_transactions_for_testing(&mut self, val: bool) {
        self.feature_flags.disallow_self_identifier_in_transactions = val;
    }

    pub fn set_commits_per_schedule_for_testing(&mut self, val: u32) {
        self.consensus_commits_per_schedule = Some(val);
    }

    pub fn set_deny_authenticator_packages_for_testing(&mut self, val: bool) {
        self.feature_flags.deny_authenticator_packages = val;
    }

    /// Keeps the config consistent with the getters that assert on this flag:
    /// enabling fills in `scorer_version` when unset, disabling also switches
    /// off `adjust_rewards_by_score` and
    /// `pass_calculated_validator_scores_to_advance_epoch`.
    pub fn set_calculate_validator_scores_for_testing(&mut self, val: bool) {
        self.feature_flags.calculate_validator_scores = val;
        if val {
            self.scorer_version.get_or_insert(1);
        } else {
            self.feature_flags.adjust_rewards_by_score = false;
            self.feature_flags
                .pass_calculated_validator_scores_to_advance_epoch = false;
        }
    }

    pub fn set_pass_calculated_validator_scores_to_advance_epoch_for_testing(&mut self, val: bool) {
        self.feature_flags
            .pass_calculated_validator_scores_to_advance_epoch = val;
    }

    pub fn set_package_metadata_with_dynamic_module_metadata_for_testing(&mut self, val: bool) {
        self.feature_flags
            .package_metadata_with_dynamic_module_metadata = val;
    }

    pub fn set_report_move_authentication_error_for_testing(&mut self, val: bool) {
        self.feature_flags.report_move_authentication_error = val;
    }

    pub fn set_leader_schedule_window_size_for_testing(&mut self, val: u32) {
        self.consensus_leader_schedule_window_size = Some(val);
    }

    pub fn set_allow_dkg_completion_after_timeout_for_testing(&mut self, val: bool) {
        self.feature_flags.allow_dkg_completion_after_timeout = val;
    }

    /// Turning the flag off also turns off `enable_pcool_flow`, which requires
    /// it.
    pub fn set_consensus_dedup_only_recorded_messages_for_testing(&mut self, val: bool) {
        self.feature_flags.consensus_dedup_only_recorded_messages = val;
        if !val {
            self.set_enable_pcool_flow_for_testing(false);
        }
    }

    /// Turning attestation off also unsets the parameters that require it.
    pub fn set_enable_validator_attestation_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_validator_attestation = val;
        if !val {
            self.unset_attestation_parameters();
        }
    }

    /// Turning the built-in authenticators off also turns `ClaimAccount` off,
    /// since a claimed account could not send without them.
    pub fn set_enable_builtin_move_authenticators_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_builtin_move_authenticators = val;
        if !val {
            self.set_enable_claim_account_transaction_for_testing(false);
        }
    }

    pub fn set_enable_claim_account_transaction_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_claim_account_transaction = val;
    }

    /// Turning SmartAccounts off also turns `ClaimAccount` off, since a claim
    /// creates a `SmartAccount`.
    pub fn set_enable_smart_accounts_for_testing(&mut self, val: bool) {
        self.feature_flags.enable_smart_accounts = val;
        if !val {
            self.set_enable_claim_account_transaction_for_testing(false);
        }
    }

    /// Turning the rule off also turns `ClaimAccount` off, since the key of a
    /// claimed address could otherwise still sign for it with a plain
    /// signature.
    pub fn set_reject_plain_signatures_for_explicit_accounts_for_testing(&mut self, val: bool) {
        self.feature_flags
            .reject_plain_signatures_for_explicit_accounts = val;
        if !val {
            self.set_enable_claim_account_transaction_for_testing(false);
        }
    }

    pub fn set_validate_identifier_inputs_for_testing(&mut self, val: bool) {
        self.feature_flags.validate_identifier_inputs = val;
    }

    /// Turning `refuted_attestation_charges_nobody` off also turns
    /// `charge_gas_owner_for_judge_rerun` off, since it requires it.
    pub fn set_refuted_attestation_charges_nobody_for_testing(&mut self, val: bool) {
        self.feature_flags.refuted_attestation_charges_nobody = val;
        if !val {
            self.set_charge_gas_owner_for_judge_rerun_for_testing(false);
        }
    }

    pub fn set_charge_gas_owner_for_judge_rerun_for_testing(&mut self, val: bool) {
        self.feature_flags.charge_gas_owner_for_judge_rerun = val;
    }
}

type OverrideFn = dyn Fn(ProtocolVersion, ProtocolConfig) -> ProtocolConfig + Send + Sync;

thread_local! {
    static CONFIG_OVERRIDE: RefCell<Option<Box<OverrideFn>>> = const { RefCell::new(None) };
}

#[must_use]
pub struct OverrideGuard;

impl Drop for OverrideGuard {
    fn drop(&mut self) {
        info!("restoring override fn");
        CONFIG_OVERRIDE.with(|ovr| {
            *ovr.borrow_mut() = None;
        });
    }
}

static BASE_CONFIG_OVERRIDES: Mutex<Vec<Arc<OverrideFn>>> = Mutex::new(Vec::new());

#[must_use]
pub struct BaseOverrideGuard {
    override_fn: Arc<OverrideFn>,
}

impl Drop for BaseOverrideGuard {
    fn drop(&mut self) {
        BASE_CONFIG_OVERRIDES
            .lock()
            .expect("no thread panics while holding the base override list")
            .retain(|f| !Arc::ptr_eq(f, &self.override_fn));
    }
}

/// Defines which limit got crossed.
/// The value which crossed the limit and value of the limit crossed are
/// embedded
#[derive(PartialEq, Eq)]
pub enum LimitThresholdCrossed {
    None,
    Soft(u128, u128),
    Hard(u128, u128),
}

/// Convenience function for comparing limit ranges
/// V::MAX must be at >= U::MAX and T::MAX
pub fn check_limit_in_range<T: Into<V>, U: Into<V>, V: PartialOrd + Into<u128>>(
    x: T,
    soft_limit: U,
    hard_limit: V,
) -> LimitThresholdCrossed {
    let x: V = x.into();
    let soft_limit: V = soft_limit.into();

    debug_assert!(soft_limit <= hard_limit);

    // It is important to preserve this comparison order because if soft_limit ==
    // hard_limit we want LimitThresholdCrossed::Hard
    if x >= hard_limit {
        LimitThresholdCrossed::Hard(x.into(), hard_limit.into())
    } else if x < soft_limit {
        LimitThresholdCrossed::None
    } else {
        LimitThresholdCrossed::Soft(x.into(), soft_limit.into())
    }
}

#[macro_export]
macro_rules! check_limit {
    ($x:expr, $hard:expr) => {
        check_limit!($x, $hard, $hard)
    };
    ($x:expr, $soft:expr, $hard:expr) => {
        check_limit_in_range($x as u64, $soft, $hard)
    };
}

/// Used to check which limits were crossed if the TX is metered (not system tx)
/// Args are: is_metered, value_to_check, metered_limit, unmetered_limit
/// metered_limit is always less than or equal to unmetered_hard_limit
#[macro_export]
macro_rules! check_limit_by_meter {
    ($is_metered:expr, $x:expr, $metered_limit:expr, $unmetered_hard_limit:expr, $metric:expr) => {{
        // If this is metered, we use the metered_limit limit as the upper bound
        let (h, metered_str) = if $is_metered {
            ($metered_limit, "metered")
        } else {
            // Unmetered gets more headroom
            ($unmetered_hard_limit, "unmetered")
        };
        use iota_protocol_config::check_limit_in_range;
        let result = check_limit_in_range($x as u64, $metered_limit, h);
        match result {
            LimitThresholdCrossed::None => {}
            LimitThresholdCrossed::Soft(_, _) => {
                $metric.with_label_values(&[metered_str, "soft"]).inc();
            }
            LimitThresholdCrossed::Hard(_, _) => {
                $metric.with_label_values(&[metered_str, "hard"]).inc();
            }
        };
        result
    }};
}

#[cfg(all(test, not(msim)))]
mod test {
    use insta::assert_yaml_snapshot;

    use super::*;

    #[test]
    fn snapshot_tests() {
        println!("\n============================================================================");
        println!("!                                                                          !");
        println!("! IMPORTANT: never update snapshots from this test. only add new versions! !");
        println!("!                                                                          !");
        println!("============================================================================\n");
        for chain_id in &[Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            // make Chain::Unknown snapshots compatible with pre-chain-id snapshots so that
            // we don't break the release-time compatibility tests. Once Chain
            // Id configs have been released everywhere, we can remove this and
            // only test Mainnet and Testnet
            let chain_str = match chain_id {
                Chain::Unknown => "".to_string(),
                _ => format!("{chain_id:?}_"),
            };
            for i in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let cur = ProtocolVersion::new(i);
                assert_yaml_snapshot!(
                    format!("{}version_{}", chain_str, cur.as_u64()),
                    ProtocolConfig::get_for_version(cur, *chain_id)
                );
            }
        }
    }

    #[test]
    fn commit_transactions_once_traversed_activation() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                assert_eq!(
                    config.consensus_commit_transactions_once_traversed(),
                    version >= if chain == Chain::Mainnet { 42 } else { 41 },
                    "unexpected activation for {chain:?} at version {version}"
                );
            }
        }
    }

    /// An environment override that turns `refuted_attestation_charges_nobody`
    /// off turns off the re-run charge that requires it too, so the overridden
    /// config passes the checks of `get_for_version`.
    #[test]
    fn env_override_of_refuted_attestation_charges_nobody_turns_the_rerun_charge_off() {
        let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
        assert!(config.charge_gas_owner_for_judge_rerun());

        config.apply_env_overrides(&[(
            "IOTA_PROTOCOL_CONFIG_FEATURE_FLAGS_OVERRIDE_REFUTED_ATTESTATION_CHARGES_NOBODY"
                .to_string(),
            "false".to_string(),
        )]);

        assert!(!config.refuted_attestation_charges_nobody());
        assert!(!config.charge_gas_owner_for_judge_rerun());
    }

    #[test]
    fn test_getters() {
        let prot: ProtocolConfig =
            ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Unknown);
        assert_eq!(
            prot.max_arguments(),
            prot.max_arguments_as_option().unwrap()
        );
    }

    #[test]
    fn only_signing_bounds_the_instantiation_loop_checker() {
        let prot = ProtocolConfig::get_for_max_version_UNSAFE();

        let signing = prot.verifier_config(Some((0, 0, 0)));
        assert!(signing.max_instantiation_loop_graph_edges.is_some());
        assert!(signing.meter_instantiation_loops);

        let execution = prot.verifier_config(None);
        assert_eq!(execution.max_instantiation_loop_graph_edges, None);
        assert!(!execution.meter_instantiation_loops);
    }

    #[test]
    fn post_consensus_verifier_config_follows_deprecate_global_storage_ops() {
        let mut prot = ProtocolConfig::get_for_max_version_UNSAFE();
        prot.set_deprecate_global_storage_ops_for_testing(false);

        assert!(
            prot.verifier_config(Some((0, 0, 0)))
                .deprecate_global_storage_ops
        );
        let post_consensus = prot.post_consensus_verifier_config();
        assert!(!post_consensus.deprecate_global_storage_ops);
        assert_eq!(
            post_consensus.max_back_edges_per_function,
            Some(prot.max_back_edges_per_function() as usize)
        );

        prot.set_deprecate_global_storage_ops_for_testing(true);
        assert!(
            prot.post_consensus_verifier_config()
                .deprecate_global_storage_ops
        );
    }

    #[test]
    fn post_consensus_verifier_config_bounds_the_instantiation_loop_checker() {
        let before = ProtocolConfig::get_for_version(ProtocolVersion::new(39), Chain::Unknown);
        let config = before.post_consensus_verifier_config();
        assert!(config.meter_instantiation_loops);
        assert_eq!(config.max_instantiation_loop_graph_edges, Some(100_000));

        let mut prot = ProtocolConfig::get_for_version(ProtocolVersion::new(40), Chain::Unknown);
        prot.set_max_instantiation_loop_graph_edges_for_testing(7);
        prot.set_meter_instantiation_loops_for_testing(false);
        let config = prot.post_consensus_verifier_config();
        assert!(!config.meter_instantiation_loops);
        assert_eq!(config.max_instantiation_loop_graph_edges, Some(7));

        // The node's signing config keeps its own values.
        let signing = prot.verifier_config(Some((0, 0, 0)));
        assert!(signing.meter_instantiation_loops);
        assert_eq!(signing.max_instantiation_loop_graph_edges, Some(100_000));
    }

    #[test]
    fn signing_and_post_consensus_instantiation_loop_limits_match() {
        let prot = ProtocolConfig::get_for_max_version_UNSAFE();
        let signing = prot.verifier_config(Some(prot.verifier_signing_limits()));
        let post_consensus = prot.post_consensus_verifier_config();

        assert_eq!(
            signing.meter_instantiation_loops,
            post_consensus.meter_instantiation_loops
        );
        assert_eq!(
            signing.max_instantiation_loop_graph_edges,
            post_consensus.max_instantiation_loop_graph_edges
        );
    }

    #[test]
    fn test_setters() {
        let mut prot: ProtocolConfig =
            ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Unknown);
        prot.set_max_arguments_for_testing(123);
        assert_eq!(prot.max_arguments(), 123);

        prot.set_max_arguments_from_str_for_testing("321".to_string());
        assert_eq!(prot.max_arguments(), 321);

        prot.disable_max_arguments_for_testing();
        assert_eq!(prot.max_arguments_as_option(), None);

        prot.set_attr_for_testing("max_arguments".to_string(), "456".to_string());
        assert_eq!(prot.max_arguments(), 456);
    }

    #[test]
    fn reject_immutable_account_creation_implies_rejecting_the_objects() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                // The getter asserts the dependency on
                // `reject_immutable_account_objects`.
                ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain)
                    .reject_immutable_account_creation();
            }
        }
    }

    #[test]
    #[should_panic(expected = "unsupported version")]
    fn max_version_test() {
        // When this does not panic, version higher than MAX_PROTOCOL_VERSION exists.
        // To fix, bump MAX_PROTOCOL_VERSION or disable this check for the version.
        let _ = ProtocolConfig::get_for_version_impl(
            ProtocolVersion::new(MAX_PROTOCOL_VERSION + 1),
            Chain::Unknown,
        );
    }

    #[test]
    fn lookup_by_string_test() {
        let prot: ProtocolConfig =
            ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Mainnet);
        // Does not exist
        assert!(prot.lookup_attr("some random string".to_string()).is_none());

        assert!(
            prot.lookup_attr("max_arguments".to_string())
                == Some(ProtocolConfigValue::u32(prot.max_arguments())),
        );

        // We didnt have this in version 1 on Mainnet
        assert!(
            prot.lookup_attr("poseidon_bn254_cost_base".to_string())
                .is_none()
        );
        assert!(
            prot.attr_map()
                .get("poseidon_bn254_cost_base")
                .unwrap()
                .is_none()
        );

        // But we did in version 1 on Devnet
        let prot: ProtocolConfig =
            ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Unknown);

        assert!(
            prot.lookup_attr("poseidon_bn254_cost_base".to_string())
                == Some(ProtocolConfigValue::u64(prot.poseidon_bn254_cost_base()))
        );
        assert!(
            prot.attr_map().get("poseidon_bn254_cost_base").unwrap()
                == &Some(ProtocolConfigValue::u64(prot.poseidon_bn254_cost_base()))
        );

        // Check feature flags
        let prot: ProtocolConfig =
            ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Mainnet);
        // Does not exist
        assert!(
            prot.feature_flags
                .lookup_attr("some random string".to_owned())
                .is_none()
        );
        assert!(
            !prot
                .feature_flags
                .attr_map()
                .contains_key("some random string")
        );

        // Was false in v1 on Mainnet
        assert!(prot.feature_flags.lookup_attr("enable_poseidon".to_owned()) == Some(false));
        assert!(
            prot.feature_flags
                .attr_map()
                .get("enable_poseidon")
                .unwrap()
                == &false
        );
        let prot: ProtocolConfig =
            ProtocolConfig::get_for_version(ProtocolVersion::new(1), Chain::Unknown);
        // Was true from v1 and up on Devnet
        assert!(prot.feature_flags.lookup_attr("enable_poseidon".to_owned()) == Some(true));
        assert!(
            prot.feature_flags
                .attr_map()
                .get("enable_poseidon")
                .unwrap()
                == &true
        );
    }

    /// A chunk limit above the executability ceiling would fail execution on
    /// every validator at once, so the configuration is rejected at startup
    /// rather than at the flip.
    #[test]
    #[should_panic(expected = "deny_rule_update_max_entries_per_tx must be positive")]
    fn deny_rule_chunk_limit_above_the_ceiling_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_pcool_flow_for_testing(true);
            config.set_deny_rule_update_max_entries_per_tx_for_testing(2048 + 1);
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// Execution and the attestor's dry run read `max_auth_gas` under
    /// attestation, so a configuration without it is rejected at startup
    /// rather than stopping the validator at the first transaction.
    #[test]
    #[should_panic(expected = "enable_validator_attestation requires max_auth_gas to be set")]
    fn attestation_without_max_auth_gas_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.disable_max_auth_gas_for_testing();
            config
        });
        let config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        assert!(
            config.enable_validator_attestation(),
            "the latest devnet configuration should run attestation"
        );
    }

    #[test]
    #[should_panic(expected = "scorer_version 3 and above require consensus_absent_rounds_min_gap")]
    fn scorer_version_3_without_absences_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_scorer_version_for_testing(3);
            config.disable_consensus_absent_rounds_min_gap_for_testing();
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// A zero chunk limit would make every delta unsplittable; the pure
    /// chunking function clamps it, but the configuration is still invalid.
    #[test]
    #[should_panic(expected = "deny_rule_update_max_entries_per_tx must be positive")]
    fn deny_rule_chunk_limit_of_zero_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_pcool_flow_for_testing(true);
            config.set_deny_rule_update_max_entries_per_tx_for_testing(0);
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// The value the flip is expected to ship stays inside the limits.
    #[test]
    fn deny_rule_chunk_limit_within_system_tx_object_id_limit_is_accepted() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_pcool_flow_for_testing(true);
            config.set_deny_rule_update_max_entries_per_tx_for_testing(1000);
            config
        });
        let config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        assert_eq!(config.deny_rule_update_max_entries_per_tx(), 1000);
    }

    /// From version 39 the P-COOL flow requires the deny rule settings, which
    /// mirror the governed deny rules into the on-chain object.
    #[test]
    #[should_panic(expected = "enable_pcool_flow requires deny_rule_update_max_entries_per_tx")]
    fn pcool_flow_without_the_deny_rule_settings_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_pcool_flow_for_testing(true);
            config.disable_deny_rule_update_max_entries_per_tx_for_testing();
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::new(39), Chain::Unknown);
    }

    /// Devnet runs the P-COOL flow from version 32, before the settings it
    /// requires exist. Those versions are not checked for them.
    #[test]
    fn devnet_versions_before_39_run_the_pcool_flow_without_its_settings() {
        for version in 32..39 {
            let config =
                ProtocolConfig::get_for_version(ProtocolVersion::new(version), Chain::Unknown);
            assert!(config.enable_pcool_flow(), "version {version}");
            assert_eq!(
                config.deny_rule_update_max_entries_per_tx_as_option(),
                None,
                "version {version}"
            );
        }
    }

    /// Devnet sets the horizon distance from version 39 on; Mainnet, Testnet
    /// and earlier versions leave it unset. An override still wins.
    #[test]
    fn horizon_distance_is_set_on_devnet_from_version_39() {
        let config = ProtocolConfig::get_for_version(ProtocolVersion::new(39), Chain::Unknown);
        assert_eq!(config.pcool_deterministic_validation_horizon_distance(), 4);
        for (version, chain) in [
            (38, Chain::Unknown),
            (39, Chain::Mainnet),
            (39, Chain::Testnet),
        ] {
            let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
            assert_eq!(
                config.pcool_deterministic_validation_horizon_distance_as_option(),
                None,
                "version {version} on {chain:?}"
            );
        }

        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_pcool_deterministic_validation_horizon_distance_for_testing(5);
            config
        });
        let config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        assert_eq!(config.pcool_deterministic_validation_horizon_distance(), 5);
    }

    /// The P-COOL flow has no horizon distance to fall back on.
    #[test]
    #[should_panic(expected = "pcool_deterministic_validation_horizon_distance")]
    fn pcool_flow_without_a_horizon_distance_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_pcool_flow_for_testing(true);
            config.disable_pcool_deterministic_validation_horizon_distance_for_testing();
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// With a horizon distance of 0, the consensus handler processing commit C
    /// would wait for C itself to be fully executed, which cannot happen before
    /// the handler finishes processing C, so the network would halt. The
    /// configuration is rejected at startup.
    #[test]
    #[should_panic(expected = "pcool_deterministic_validation_horizon_distance")]
    fn horizon_distance_of_zero_with_the_pcool_flow_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_pcool_flow_for_testing(true);
            config.set_pcool_deterministic_validation_horizon_distance_for_testing(0);
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// Every version from 39 and chain that turns the P-COOL flow on sets a
    /// positive horizon distance and the verifier limits post-consensus
    /// validation meters published packages with.
    #[test]
    fn every_version_with_the_pcool_flow_sets_its_requirements() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in 39..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                if config.enable_pcool_flow() {
                    assert!(
                        config
                            .pcool_deterministic_validation_horizon_distance_as_option()
                            .is_some_and(|distance| distance > 0),
                        "version {version} on {chain:?} runs the P-COOL flow without a positive \
                         horizon distance"
                    );
                    assert!(
                        config
                            .max_meter_ticks_regex_reference_safety_as_option()
                            .is_some(),
                        "version {version} on {chain:?} runs the P-COOL flow without the \
                         regex reference safety budget"
                    );
                }
            }
        }
    }

    /// Testnet runs the P-COOL flow and validator attestation from version 42.
    /// Its rewards follow the scores, and the scores it passes are not the
    /// calculated ones, so only the cut for refuted attestations lowers a
    /// reward.
    #[test]
    fn testnet_lowers_rewards_only_for_refuted_attestations() {
        let testnet = ProtocolConfig::get_for_version(ProtocolVersion::new(42), Chain::Testnet);
        assert!(testnet.enable_pcool_flow());
        assert!(testnet.enable_validator_attestation());
        assert!(
            testnet
                .attestation_max_refuted_units_squared_as_option()
                .is_some()
        );
        assert!(testnet.adjust_rewards_by_score());
        assert!(testnet.pass_validator_scores_to_advance_epoch());
        assert!(!testnet.pass_calculated_validator_scores_to_advance_epoch());
    }

    /// The penalty for refuted attestations cuts a validator's score, and the
    /// cut lowers its reward only where rewards follow the scores.
    #[test]
    fn refuted_attestation_penalty_requires_rewards_adjusted_by_score() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                if config
                    .attestation_max_refuted_units_squared_as_option()
                    .is_some()
                {
                    assert!(
                        config.adjust_rewards_by_score(),
                        "version {version} on {chain:?} penalizes refuted attestations while \
                         rewards do not follow the scores"
                    );
                }
            }
        }
    }

    /// The penalty's value is calibrated for refuted attestations of one to
    /// two `gas_rounding_step`s, execution's run plus the judge's re-run.
    /// At least one holds while the smallest gas budget, `base_tx_cost_fixed`,
    /// covers a step. At most two holds while `max_auth_gas` buys no more than
    /// one step per run at a gas price of 1,000, and while a refuted
    /// attestation charges nobody: a gas owner that pays is also charged for
    /// reading the inputs. Version 41 set the penalty before that flag existed.
    #[test]
    fn refuted_attestation_penalty_requires_one_to_two_rounding_steps_per_attestation() {
        const GAS_PRICE: u64 = 1_000;
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                if config
                    .attestation_max_refuted_units_squared_as_option()
                    .is_some()
                {
                    assert!(
                        config.base_tx_cost_fixed() >= config.gas_rounding_step(),
                        "version {version} on {chain:?} penalizes refuted attestations while \
                         the smallest gas budget covers less than one gas_rounding_step"
                    );
                    assert!(
                        config.max_auth_gas() <= config.gas_rounding_step() * GAS_PRICE,
                        "version {version} on {chain:?} penalizes refuted attestations while \
                         max_auth_gas buys more than one gas_rounding_step"
                    );
                    assert!(
                        version == 41 || config.refuted_attestation_charges_nobody(),
                        "version {version} on {chain:?} penalizes refuted attestations while \
                         one can charge a gas owner that authorized the transaction"
                    );
                }
            }
        }
    }

    /// Turning the P-COOL flow on for a test also turns on what it requires,
    /// as a version that turns it on must, whatever the version the test
    /// starts from.
    #[test]
    fn enabling_the_pcool_flow_for_testing_enables_its_requirements() {
        let mut config = ProtocolConfig::get_for_version(
            ProtocolVersion::new(MIN_PROTOCOL_VERSION),
            Chain::Unknown,
        );
        assert!(
            config
                .max_meter_ticks_regex_reference_safety_as_option()
                .is_none()
        );
        config.set_enable_pcool_flow_for_testing(true);
        assert!(config.enable_pcool_flow());
        assert_eq!(config.max_meter_ticks_regex_reference_safety(), 2_200_000);
        assert!(config.consensus_dedup_only_recorded_messages());
        assert_eq!(config.pcool_deterministic_validation_horizon_distance(), 4);
        assert_eq!(config.deny_rule_update_max_entries_per_tx(), 1000);
    }

    /// An override that returns an older version's config for every version
    /// asked for, as `TestAuthorityBuilder` installs, is checked against the
    /// version of that config, which runs the P-COOL flow on Devnet before the
    /// settings it requires exist.
    #[test]
    fn an_override_returning_an_older_config_is_checked_against_its_version() {
        let older = ProtocolConfig::get_for_version(ProtocolVersion::new(37), Chain::Unknown);
        assert!(older.enable_pcool_flow());
        assert!(!older.consensus_dedup_only_recorded_messages());
        let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, _| older.clone());
        let config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        assert_eq!(config.version, ProtocolVersion::new(37));
    }

    /// Without `consensus_dedup_only_recorded_messages` the consensus handler
    /// could skip a message as a duplicate of one only some validators saw
    /// dropped, so the combination is rejected at startup.
    #[test]
    #[should_panic(expected = "enable_pcool_flow requires consensus_dedup_only_recorded_messages")]
    fn pcool_flow_without_dedup_of_recorded_messages_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.feature_flags.consensus_dedup_only_recorded_messages = false;
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// With sponsor-only pre-consensus authentication, a sponsor alone could get
    /// a transaction sequenced that locks a Move account's owned objects, so
    /// the P-COOL flow excludes it.
    #[test]
    #[should_panic(
        expected = "enable_pcool_flow excludes pre_consensus_sponsor_only_move_authentication"
    )]
    fn pcool_flow_with_sponsor_only_pre_consensus_authentication_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config
                .feature_flags
                .pre_consensus_sponsor_only_move_authentication = true;
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    /// Turning the P-COOL flow on for testing turns sponsor-only pre-consensus
    /// authentication off, which Testnet's version 34 has on.
    #[test]
    fn turning_the_pcool_flow_on_turns_sponsor_only_authentication_off() {
        let mut config = ProtocolConfig::get_for_version(ProtocolVersion::new(34), Chain::Testnet);
        assert!(config.pre_consensus_sponsor_only_move_authentication());
        config.set_enable_pcool_flow_for_testing(true);
        assert!(!config.pre_consensus_sponsor_only_move_authentication());
    }

    /// A test that turns a requirement off keeps a valid config instead of
    /// tripping the startup check.
    #[test]
    fn disabling_a_requirement_for_testing_disables_the_pcool_flow() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_consensus_dedup_only_recorded_messages_for_testing(false);
            config
        });
        let config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        assert!(!config.enable_pcool_flow());
    }

    #[test]
    fn every_version_meets_the_max_concurrent_execution_workers_requirements() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                let Some(execution_workers) = config.max_concurrent_execution_workers_as_option()
                else {
                    continue;
                };
                let at = format!("version {version} on {chain:?}");
                assert!(execution_workers > 0, "{at}");
                assert!(config.enable_pcool_flow(), "{at}");
                assert!(
                    config
                        .max_accumulated_txn_cost_per_object_in_mysticeti_commit_as_option()
                        .is_some(),
                    "{at}"
                );
                assert!(
                    !config.per_object_congestion_control_mode().is_none(),
                    "{at}"
                );
                assert!(
                    config.congestion_control_gas_price_feedback_mechanism(),
                    "{at}"
                );
                assert!(
                    !config.separate_gas_price_feedback_mechanism_for_randomness(),
                    "{at}"
                );
            }
        }
    }

    /// Sets 8 execution workers and turns off the separate randomness gas
    /// price feedback they exclude. The latest Devnet config meets their
    /// other requirements.
    fn with_max_concurrent_execution_workers(mut config: ProtocolConfig) -> ProtocolConfig {
        config.set_max_concurrent_execution_workers_for_testing(8);
        config.set_separate_gas_price_feedback_mechanism_for_randomness_for_testing(false);
        config
    }

    #[test]
    #[should_panic(expected = "excludes separate_gas_price_feedback_mechanism_for_randomness")]
    fn max_concurrent_execution_workers_with_separate_randomness_gas_price_feedback_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, config| {
            let mut config = with_max_concurrent_execution_workers(config);
            config.set_separate_gas_price_feedback_mechanism_for_randomness_for_testing(true);
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    #[test]
    #[should_panic(expected = "max_concurrent_execution_workers requires enable_pcool_flow")]
    fn max_concurrent_execution_workers_without_the_pcool_flow_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, config| {
            let mut config = with_max_concurrent_execution_workers(config);
            config.feature_flags.enable_pcool_flow = false;
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    #[test]
    #[should_panic(
        expected = "max_concurrent_execution_workers requires max_accumulated_txn_cost_per_object_in_mysticeti_commit"
    )]
    fn max_concurrent_execution_workers_without_per_object_congestion_control_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, config| {
            let mut config = with_max_concurrent_execution_workers(config);
            config.disable_max_accumulated_txn_cost_per_object_in_mysticeti_commit_for_testing();
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    #[test]
    #[should_panic(expected = "requires a per_object_congestion_control_mode other than None")]
    fn max_concurrent_execution_workers_with_congestion_control_mode_none_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, config| {
            let mut config = with_max_concurrent_execution_workers(config);
            config.set_per_object_congestion_control_mode_for_testing(
                PerObjectCongestionControlMode::None,
            );
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    #[test]
    #[should_panic(
        expected = "max_concurrent_execution_workers requires congestion_control_gas_price_feedback_mechanism"
    )]
    fn max_concurrent_execution_workers_without_gas_price_feedback_is_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, config| {
            let mut config = with_max_concurrent_execution_workers(config);
            config.set_congestion_control_gas_price_feedback_mechanism_for_testing(false);
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    #[test]
    #[should_panic(expected = "max_concurrent_execution_workers must be positive")]
    fn zero_execution_workers_are_rejected() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, config| {
            let mut config = with_max_concurrent_execution_workers(config);
            config.set_max_concurrent_execution_workers_for_testing(0);
            config
        });
        let _ = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    }

    #[test]
    fn limit_range_fn_test() {
        let low = 100u32;
        let high = 10000u64;

        assert!(check_limit!(1u8, low, high) == LimitThresholdCrossed::None);
        assert!(matches!(
            check_limit!(255u16, low, high),
            LimitThresholdCrossed::Soft(255u128, 100)
        ));
        // This wont compile because lossy
        // assert!(check_limit!(100000000u128, low, high) ==
        // LimitThresholdCrossed::None); This wont compile because lossy
        // assert!(check_limit!(100000000usize, low, high) ==
        // LimitThresholdCrossed::None);

        assert!(matches!(
            check_limit!(2550000u64, low, high),
            LimitThresholdCrossed::Hard(2550000, 10000)
        ));

        assert!(matches!(
            check_limit!(2550000u64, high, high),
            LimitThresholdCrossed::Hard(2550000, 10000)
        ));

        assert!(matches!(
            check_limit!(1u8, high),
            LimitThresholdCrossed::None
        ));

        assert!(check_limit!(255u16, high) == LimitThresholdCrossed::None);

        assert!(matches!(
            check_limit!(2550000u64, high),
            LimitThresholdCrossed::Hard(2550000, 10000)
        ));
    }

    /// Every version and chain that accepts `ClaimAccount` runs the P-COOL
    /// flow, whose post-consensus validation is what keeps a second claim of
    /// an address from being kept.
    #[test]
    fn every_version_with_claim_account_runs_the_pcool_flow() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                assert!(
                    !config.enable_claim_account_transaction() || config.enable_pcool_flow(),
                    "version {version} on {chain:?} accepts ClaimAccount without the P-COOL flow"
                );
            }
        }
    }

    /// Every version and chain that accepts `ClaimAccount` sets the costs of
    /// the natives the claim calls. A claim has no shared input, so only the
    /// execution worker limit can defer or cancel it, and where that limit is
    /// set the address of a failed claim can be claimed again (see
    /// `allow_claim_account_after_failed_claim`). Overrides in tests are not
    /// covered.
    #[test]
    fn every_version_with_claim_account_sets_the_native_costs() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                if !config.enable_claim_account_transaction() {
                    continue;
                }
                for (name, cost) in [
                    (
                        "ed25519_ed25519_validate_pubkey_cost_base",
                        config.ed25519_ed25519_validate_pubkey_cost_base_as_option(),
                    ),
                    (
                        "ecdsa_k1_secp256k1_validate_pubkey_cost_base",
                        config.ecdsa_k1_secp256k1_validate_pubkey_cost_base_as_option(),
                    ),
                    (
                        "ecdsa_r1_secp256r1_validate_pubkey_cost_base",
                        config.ecdsa_r1_secp256r1_validate_pubkey_cost_base_as_option(),
                    ),
                    (
                        "multisig_multisig_validate_pubkey_cost_base",
                        config.multisig_multisig_validate_pubkey_cost_base_as_option(),
                    ),
                    (
                        "public_key_to_iota_address_impl_cost_base",
                        config.public_key_to_iota_address_impl_cost_base_as_option(),
                    ),
                ] {
                    assert!(
                        cost.is_some(),
                        "version {version} on {chain:?} accepts ClaimAccount without {name}"
                    );
                }
            }
        }
    }

    /// Every version and chain that accepts `ClaimAccount` rejects plain
    /// signatures for the addresses claims make explicit, and once a version
    /// rejects them, every later version does too, whether or not it still
    /// accepts claims. Otherwise a claimed address would accept plain
    /// signatures again.
    #[test]
    fn plain_signatures_for_explicit_accounts_stay_rejected() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            let mut rejected_since = None;
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                let rejects = config.reject_plain_signatures_for_explicit_accounts();
                assert!(
                    !config.enable_claim_account_transaction() || rejects,
                    "version {version} on {chain:?} accepts ClaimAccount but not the rule \
                     that rejects plain signatures for claimed addresses"
                );
                if let Some(since) = rejected_since {
                    assert!(
                        rejects,
                        "version {version} on {chain:?} accepts plain signatures for claimed \
                         addresses again, although version {since} rejected them"
                    );
                } else if rejects {
                    rejected_since = Some(version);
                }
            }
        }
    }

    /// Every version and chain that accepts `ClaimAccount` has the built-in
    /// Move authenticators on, and so does every later version, whether or not
    /// it still accepts claims. A claimed account authenticates with them and
    /// its address accepts no plain signature, so without them it could not
    /// send a transaction, not even the one that rotates its authenticator.
    #[test]
    fn builtin_move_authenticators_stay_enabled_after_claims() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            let mut claims_since = None;
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                if claims_since.is_none() && config.enable_claim_account_transaction() {
                    claims_since = Some(version);
                }
                if let Some(since) = claims_since {
                    assert!(
                        config.enable_builtin_move_authenticators(),
                        "version {version} on {chain:?} turns the built-in Move authenticators \
                         off, although version {since} accepted ClaimAccount"
                    );
                }
            }
        }
    }

    /// A claim creates a `SmartAccount`, so a configuration that accepts claims
    /// with SmartAccounts off is rejected.
    #[test]
    #[should_panic(
        expected = "enable_claim_account_transaction requires enable_smart_accounts to be set"
    )]
    fn claim_account_without_smart_accounts_is_rejected() {
        let mut config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        config.set_enable_smart_accounts_for_testing(false);
        // Turning SmartAccounts off turns claims off too; turn them back on.
        config.set_enable_claim_account_transaction_for_testing(true);
        config.enable_claim_account_transaction();
    }

    /// Only post-consensus validation keeps a second claim of an address out,
    /// so a configuration that accepts claims with the P-COOL flow off is
    /// rejected.
    #[test]
    #[should_panic(
        expected = "enable_claim_account_transaction requires enable_pcool_flow to be set"
    )]
    fn claim_account_without_pcool_flow_is_rejected() {
        let mut config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        config.set_enable_pcool_flow_for_testing(false);
        // Turning the flow off turns claims off too; turn them back on.
        config.set_enable_claim_account_transaction_for_testing(true);
        config.enable_claim_account_transaction();
    }

    /// A claimed address accepts no plain signature, so a configuration that
    /// accepts claims without `reject_plain_signatures_for_explicit_accounts`
    /// is rejected.
    #[test]
    #[should_panic(expected = "requires reject_plain_signatures_for_explicit_accounts to be set")]
    fn claim_account_without_rejecting_plain_signatures_is_rejected() {
        let mut config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        config.set_reject_plain_signatures_for_explicit_accounts_for_testing(false);
        // Turning the rule off turns claims off too; turn them back on.
        config.set_enable_claim_account_transaction_for_testing(true);
        config.enable_claim_account_transaction();
    }

    /// An address can be claimed again after a failed claim exactly where
    /// claims are accepted under the execution worker limit.
    #[test]
    fn allow_claim_account_after_failed_claim_follows_the_execution_worker_limit() {
        let mut config = ProtocolConfig::get_for_version(ProtocolVersion::MAX, Chain::Unknown);
        assert!(config.enable_claim_account_transaction());
        config.disable_max_concurrent_execution_workers_for_testing();
        assert!(!config.allow_claim_account_after_failed_claim());

        config.set_max_concurrent_execution_workers_for_testing(1);
        assert!(config.allow_claim_account_after_failed_claim());

        config.set_enable_claim_account_transaction_for_testing(false);
        assert!(!config.allow_claim_account_after_failed_claim());
    }

    /// Every version and chain where an address can be claimed again after a
    /// failed claim limits the failed claims of an address in an epoch, so
    /// the lookup of the lock on an address takes a limited number of steps.
    /// Overrides in tests are not covered.
    #[test]
    fn every_version_that_allows_a_claim_after_a_failed_claim_limits_the_failed_claims() {
        for chain in [Chain::Unknown, Chain::Mainnet, Chain::Testnet] {
            for version in MIN_PROTOCOL_VERSION..=MAX_PROTOCOL_VERSION {
                let config = ProtocolConfig::get_for_version(ProtocolVersion::new(version), chain);
                if !config.allow_claim_account_after_failed_claim() {
                    continue;
                }
                assert!(
                    config
                        .claim_account_max_failed_claims_per_address_as_option()
                        .is_some_and(|max| max > 0),
                    "version {version} on {chain:?} lets an address be claimed again after a \
                     failed claim without a positive claim_account_max_failed_claims_per_address"
                );
            }
        }
    }
}
