// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! A `Simulacrum` of IOTA.
//!
//! The word simulacrum is latin for "likeness, semblance", it is also a spell
//! in D&D which creates a copy of a creature which then follows the player's
//! commands and wishes. As such this crate provides the [`Simulacrum`] type
//! which is a implementation or instantiation of a iota blockchain, one which
//! doesn't do anything unless acted upon.
//!
//! [`Simulacrum`]: crate::Simulacrum

mod epoch_state;
pub mod store;
pub mod transaction_executor;

use std::{
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, RwLock},
};

use anyhow::{Result, anyhow};
use fastcrypto::traits::Signer;
use iota_config::{
    genesis, transaction_deny_config::TransactionDenyConfig,
    verifier_signing_config::VerifierSigningConfig,
};
use iota_node_storage::{GrpcIndexes, GrpcStateReader};
use iota_protocol_config::ProtocolVersion;
use iota_sdk_types::{
    Address, CheckpointContents, CheckpointContentsDigest, CheckpointDigest, ConsensusCommitDigest,
    EndOfEpochData, EndOfEpochTransactionKind, GasPayment, ObjectId, StructTag, SystemPackage,
    Transaction, TransactionDigest, TransactionEffects, TransactionEvents, TransactionKind,
};
use iota_storage::blob::{Blob, BlobEncoding};
use iota_swarm_config::{
    genesis_config::AccountConfig, network_config::NetworkConfig,
    network_config_builder::ConfigBuilder,
};
use iota_types::{
    base_types::{AuthorityName, EpochId, VersionNumber},
    committee::Committee,
    crypto::AuthoritySignature,
    digests::ChainIdentifier,
    error::ExecutionError,
    gas_coin::{GasCoin, NANOS_PER_IOTA},
    inner_temporary_store::InnerTemporaryStore,
    iota_system_state::{
        IotaSystemState, IotaSystemStateTrait, epoch_start_iota_system_state::EpochStartSystemState,
    },
    messages_checkpoint::{CheckpointContentsExt, CheckpointSequenceNumber, VerifiedCheckpoint},
    mock_checkpoint_builder::{MockCheckpointBuilder, ValidatorKeypairProvider},
    object::Object,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    signature::VerifyParams,
    storage::{EpochInfoV2, ObjectStore, ReadStore},
    supported_protocol_versions::SupportedProtocolVersions,
    transaction::{TransactionAPI, TransactionEnvelope, VerifiedTransaction},
};
use rand::{rand_core::UnwrapErr, rngs::SysRng};

pub use self::store::{SimulatorStore, in_mem_store::InMemoryStore};
use self::{epoch_state::EpochState, store::in_mem_store::KeyStore};

/// A `Simulacrum` of IOTA.
///
/// This type represents a simulated instantiation of an IOTA blockchain that
/// needs to be driven manually, that is time doesn't advance and checkpoints
/// are not formed unless explicitly requested.
///
/// See [module level][mod] documentation for more details.
///
/// [mod]: index.html
pub struct Simulacrum<R = UnwrapErr<SysRng>, Store: SimulatorStore = InMemoryStore> {
    // Mutable state protected by RwLock for thread-safe interior mutability
    inner: RwLock<SimulacrumInner<R, Store>>,
    // Immutable config - can be accessed directly
    deny_config: TransactionDenyConfig,
    verifier_signing_config: VerifierSigningConfig,
}

struct SimulacrumInner<R, Store: SimulatorStore> {
    rng: R,
    keystore: KeyStore,
    #[expect(unused)]
    genesis: genesis::Genesis,
    chain_identifier: ChainIdentifier,
    store: Store,
    checkpoint_builder: MockCheckpointBuilder,

    // Epoch specific data
    epoch_state: EpochState,
    data_ingestion_path: Option<PathBuf>,
}

impl Simulacrum {
    /// Create a new, random Simulacrum instance using an `OsRng` as the source
    /// of randomness.
    #[expect(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::new_with_rng(UnwrapErr(SysRng))
    }
}

impl<R> Simulacrum<R>
where
    R: rand::CryptoRng,
{
    /// Create a new Simulacrum instance using the provided `rng`.
    ///
    /// This allows you to create a fully deterministic initial chainstate when
    /// a seeded rng is used.
    ///
    /// ```
    /// use rand::{SeedableRng, rngs::StdRng};
    /// use simulacrum::Simulacrum;
    ///
    /// # fn main() {
    /// let mut rng = StdRng::seed_from_u64(1);
    /// let simulacrum = Simulacrum::new_with_rng(rng);
    /// # }
    /// ```
    pub fn new_with_rng(mut rng: R) -> Self {
        let config = ConfigBuilder::new_with_temp_dir()
            .rng(&mut rng)
            .with_chain_start_timestamp_ms(1)
            .deterministic_committee_size(NonZeroUsize::new(1).unwrap())
            .build();
        Self::new_with_network_config_in_mem(&config, rng)
    }

    pub fn new_with_protocol_version_and_accounts(
        mut rng: R,
        chain_start_timestamp_ms: u64,
        protocol_version: ProtocolVersion,
        account_configs: Vec<AccountConfig>,
    ) -> Self {
        let config = ConfigBuilder::new_with_temp_dir()
            .rng(&mut rng)
            .with_chain_start_timestamp_ms(chain_start_timestamp_ms)
            .deterministic_committee_size(NonZeroUsize::new(1).unwrap())
            .with_protocol_version(protocol_version)
            // The protocol version never changes, so validators only need the stake it
            // requires.
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                protocol_version.as_u64(),
                protocol_version.as_u64(),
            ))
            .with_accounts(account_configs)
            .build();
        Self::new_with_network_config_in_mem(&config, rng)
    }

    fn new_with_network_config_in_mem(config: &NetworkConfig, rng: R) -> Self {
        let store = InMemoryStore::new(&config.genesis);
        Self::new_with_network_config_store(config, rng, store)
    }
}

impl<R, S: store::SimulatorStore> Simulacrum<R, S> {
    pub fn new_with_network_config_store(config: &NetworkConfig, rng: R, store: S) -> Self {
        let keystore = KeyStore::from_network_config(config);
        let genesis_checkpoint = config.genesis.checkpoint();
        let chain_identifier = ChainIdentifier::from(*genesis_checkpoint.digest());
        let checkpoint_builder = MockCheckpointBuilder::new(genesis_checkpoint);

        let genesis = &config.genesis;
        let epoch_state = EpochState::new(genesis.iota_system_object());

        Self {
            deny_config: TransactionDenyConfig::default(),
            verifier_signing_config: VerifierSigningConfig::default(),
            inner: RwLock::new(SimulacrumInner {
                rng,
                keystore,
                genesis: genesis.clone(),
                chain_identifier,
                store,
                checkpoint_builder,
                epoch_state,
                data_ingestion_path: None,
            }),
        }
    }

    /// Attempts to execute the provided transaction.
    ///
    /// The provided transaction undergoes the same types of checks that a
    /// Validator does prior to signing and executing in the production
    /// system. Some of these checks are as follows:
    /// - User signature is valid
    /// - Sender owns all OwnedObject inputs
    /// - etc
    ///
    /// If the above checks are successful then the transaction is immediately
    /// executed, enqueued to be included in the next checkpoint (the next
    /// time `create_checkpoint` is called) and the corresponding
    /// TransactionEffects are returned.
    pub fn execute_transaction(
        &self,
        transaction: TransactionEnvelope,
    ) -> anyhow::Result<(TransactionEffects, Option<ExecutionError>)> {
        let mut inner = self.inner.write().unwrap();
        let transaction = transaction.try_into_verified_for_testing(
            &VerifyParams::from_protocol_config(inner.epoch_state.protocol_config()),
        )?;

        let (inner_temporary_store, _, effects, execution_error_opt) =
            inner.epoch_state.execute_transaction(
                &inner.store,
                inner.chain_identifier,
                &self.deny_config,
                &self.verifier_signing_config,
                &transaction,
            )?;

        let InnerTemporaryStore {
            written, events, ..
        } = inner_temporary_store;

        inner.store.insert_executed_transaction(
            transaction.clone(),
            effects.clone(),
            events,
            written,
        );

        // Insert into checkpoint builder
        inner
            .checkpoint_builder
            .push_transaction(transaction, effects.clone());
        Ok((effects, execution_error_opt.err()))
    }

    /// Simulate a transaction without committing changes.
    /// This is useful for testing transaction behavior without modifying state.
    pub fn simulate_transaction(
        &self,
        transaction: Transaction,
        checks: iota_types::transaction_executor::VmChecks,
    ) -> iota_types::error::IotaResult<iota_types::transaction_executor::SimulateTransactionResult>
    {
        let inner = self.inner.read().unwrap();
        inner.epoch_state.simulate_transaction(
            &inner.store,
            inner.chain_identifier,
            &self.deny_config,
            &self.verifier_signing_config,
            transaction,
            checks,
        )
    }

    /// Creates the next Checkpoint using the Transactions enqueued since the
    /// last checkpoint was created.
    pub fn create_checkpoint(&self) -> VerifiedCheckpoint {
        let (checkpoint, contents) = {
            let mut inner = self.inner.write().unwrap();
            let committee = CommitteeWithKeys::new(&inner.keystore, inner.epoch_state.committee());
            let timestamp_ms = inner.store.get_clock().timestamp_ms;
            let (checkpoint, contents, _) =
                inner.checkpoint_builder.build(&committee, timestamp_ms);
            inner.store.insert_checkpoint(checkpoint.clone());
            inner.store.insert_checkpoint_contents(contents.clone());
            (checkpoint, contents)
        };
        // Release lock before expensive data ingestion operation
        self.process_data_ingestion(checkpoint.clone(), contents)
            .unwrap();
        checkpoint
    }

    /// Advances the clock by `duration`.
    ///
    /// This creates and executes a ConsensusCommitPrologue transaction which
    /// advances the chain Clock by the provided duration.
    pub fn advance_clock(&self, duration: std::time::Duration) -> TransactionEffects {
        let mut inner = self.inner.write().unwrap();
        let epoch = inner.epoch_state.epoch();
        let round = inner.epoch_state.next_consensus_round();
        let timestamp_ms = inner.store.get_clock().timestamp_ms + duration.as_millis() as u64;
        drop(inner);

        let consensus_commit_prologue_transaction =
            VerifiedTransaction::new_consensus_commit_prologue_v1(
                epoch,
                round,
                timestamp_ms,
                ConsensusCommitDigest::default(),
                Vec::new(),
            );

        self.execute_transaction(consensus_commit_prologue_transaction.into())
            .expect("advancing the clock cannot fail")
            .0
    }

    /// Advances the epoch.
    ///
    /// This creates and executes an EndOfEpoch transaction which advances the
    /// chain into the next epoch. Since it is required to be the final
    /// transaction in an epoch, the final checkpoint in the epoch is also
    /// created.
    ///
    /// NOTE: This function does not currently support updating the protocol
    /// version or the system packages.
    ///
    /// With `create_deny_rules_object`, the end-of-epoch transaction also
    /// creates the `TransactionDenyRules` object (requires the
    /// `enable_pcool_flow` feature flag).
    ///
    /// Returns the effects of the end-of-epoch transaction.
    ///
    /// # Panics
    ///
    /// Panics if the end-of-epoch transaction cannot be executed or fails.
    pub fn advance_epoch(&self, create_deny_rules_object: bool) -> TransactionEffects {
        let inner = self.inner.read().unwrap();
        let current_epoch = inner.epoch_state.epoch();
        let next_epoch = current_epoch + 1;
        let next_epoch_protocol_version = inner.epoch_state.protocol_version();
        let gas_cost_summary = inner
            .checkpoint_builder
            .epoch_rolling_gas_cost_summary()
            .clone();
        let epoch_start_timestamp_ms = inner.store.get_clock().timestamp_ms;
        let pass_validator_scores = inner
            .epoch_state
            .protocol_config()
            .pass_validator_scores_to_advance_epoch();
        let adjust_rewards_by_score = inner
            .epoch_state
            .protocol_config()
            .adjust_rewards_by_score();
        let committee_size = inner.epoch_state.committee().num_members();
        drop(inner);

        // One full score per validator, so rewards stay unadjusted. This
        // mirrors the node's default when locally calculated scores are not
        // passed. Must match MAX_SCORE in validator_set.move.
        const MAX_SCORE: u64 = u16::MAX as u64 + 1;
        let scores = vec![MAX_SCORE; committee_size];

        let next_epoch_system_package_bytes: Vec<SystemPackage> = vec![];
        let mut kinds = Vec::new();
        if create_deny_rules_object {
            kinds.push(EndOfEpochTransactionKind::TransactionDenyRulesCreate);
        }
        // Mirror the node's kind selection: the framework's `advance_epoch`
        // expects the V4 argument shape when the flag is enabled.
        kinds.push(if pass_validator_scores {
            EndOfEpochTransactionKind::new_change_epoch_v4(
                next_epoch,
                next_epoch_protocol_version.as_u64(),
                gas_cost_summary.storage_cost,
                gas_cost_summary.computation_cost,
                gas_cost_summary.computation_cost_burned,
                gas_cost_summary.storage_rebate,
                gas_cost_summary.non_refundable_storage_fee,
                epoch_start_timestamp_ms,
                next_epoch_system_package_bytes,
                vec![],
                scores,
                adjust_rewards_by_score,
            )
        } else {
            EndOfEpochTransactionKind::new_change_epoch_v3(
                next_epoch,
                next_epoch_protocol_version.as_u64(),
                gas_cost_summary.storage_cost,
                gas_cost_summary.computation_cost,
                gas_cost_summary.computation_cost_burned,
                gas_cost_summary.storage_rebate,
                gas_cost_summary.non_refundable_storage_fee,
                epoch_start_timestamp_ms,
                next_epoch_system_package_bytes,
                vec![],
            )
        });

        let tx = VerifiedTransaction::new_end_of_epoch_transaction(kinds);
        let (effects, execution_error) = self
            .execute_transaction(tx.into())
            .expect("advancing the epoch cannot fail");
        assert!(
            execution_error.is_none(),
            "the end-of-epoch transaction failed: {execution_error:?}, {effects:?}"
        );

        let (checkpoint, contents, new_epoch_state) = {
            let mut inner = self.inner.write().unwrap();
            let system_state = inner.store.get_system_state();
            // On same-version epoch changes, carry the current protocol config
            // over instead of re-resolving it from the version, so feature
            // flags customized for testing survive the epoch change.
            let prev_protocol_config = inner.epoch_state.protocol_config();
            let new_epoch_state =
                if system_state.protocol_version() == prev_protocol_config.version.as_u64() {
                    EpochState::new_with_config(prev_protocol_config.clone(), system_state)
                } else {
                    EpochState::new(system_state)
                };
            let end_of_epoch_data = EndOfEpochData {
                next_epoch_committee: new_epoch_state.committee().committee_members(),
                next_epoch_protocol_version: next_epoch_protocol_version.as_u64(),
                epoch_commitments: vec![],
                // Do not simulate supply changes for now.
                epoch_supply_change: 0,
            };
            let (checkpoint, contents, _) = {
                let committee =
                    CommitteeWithKeys::new(&inner.keystore, inner.epoch_state.committee());
                let timestamp_ms = inner.store.get_clock().timestamp_ms;
                inner.checkpoint_builder.build_end_of_epoch(
                    &committee,
                    timestamp_ms,
                    next_epoch,
                    end_of_epoch_data,
                )
            };

            inner.store.insert_checkpoint(checkpoint.clone());
            inner.store.insert_checkpoint_contents(contents.clone());
            inner
                .store
                .update_last_checkpoint_of_epoch(current_epoch, checkpoint.sequence_number());
            (checkpoint, contents, new_epoch_state)
        };

        // Process data ingestion without holding the lock
        self.process_data_ingestion(checkpoint, contents).unwrap();

        // Finally, update the epoch state
        let mut inner = self.inner.write().unwrap();
        inner.epoch_state = new_epoch_state;

        effects
    }

    /// Execute a function with read access to the store.
    ///
    /// This provides thread-safe access to the underlying store by locking it
    /// for the duration of the closure execution.
    pub fn with_store<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&S) -> T,
    {
        let inner = self.inner.read().unwrap();
        f(&inner.store)
    }

    /// Execute a function with read access to the keystore.
    ///
    /// This provides thread-safe access to the keystore by locking it
    /// for the duration of the closure execution.
    pub fn with_keystore<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&KeyStore) -> T,
    {
        let inner = self.inner.read().unwrap();
        f(&inner.keystore)
    }

    pub fn epoch_start_state(&self) -> EpochStartSystemState {
        let inner = self.inner.read().unwrap();
        inner.epoch_state.epoch_start_state()
    }

    /// Execute a function with mutable access to the internally held RNG.
    ///
    /// Provides mutable access to the RNG used to create this Simulacrum for
    /// use as a source of randomness. Using a seeded RNG to build a
    /// Simulacrum and then utilizing the stored RNG as a source of
    /// randomness can lead to a fully deterministic chain evolution.
    pub fn with_rng<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&mut R) -> T,
    {
        let mut inner = self.inner.write().unwrap();
        f(&mut inner.rng)
    }

    /// Return the reference gas price for the current epoch
    pub fn reference_gas_price(&self) -> u64 {
        self.inner.read().unwrap().epoch_state.reference_gas_price()
    }

    /// Request that `amount` Nanos be sent to `address` from a faucet account.
    ///
    /// ```
    /// use iota_sdk_types::Address;
    /// use iota_types::gas_coin::NANOS_PER_IOTA;
    /// use simulacrum::Simulacrum;
    ///
    /// # fn main() {
    /// let mut simulacrum = Simulacrum::new();
    /// let address = simulacrum.with_rng(|rng| Address::random_with(rng));
    /// simulacrum.request_gas(address, NANOS_PER_IOTA).unwrap();
    ///
    /// // `account` now has a Coin<IOTA> object with single IOTA in it.
    /// // ...
    /// # }
    /// ```
    pub fn request_gas(&self, address: Address, amount: u64) -> Result<TransactionEffects> {
        // For right now we'll just use the first account as the `faucet` account. We
        // may want to explicitly cordon off the faucet account from the rest of
        // the accounts though.
        let (sender, key) = self.with_keystore(|keystore| -> Result<(Address, _)> {
            let (s, k) = keystore
                .accounts()
                .next()
                .ok_or_else(|| anyhow!("no accounts available in keystore"))?;
            Ok((*s, k.clone()))
        })?;

        let object = self
            .with_store(|store| {
                store.owned_objects(sender).find(|object| {
                    object.is_gas_coin()
                        && object.get_coin_value_unchecked() > amount + NANOS_PER_IOTA
                })
            })
            .ok_or_else(|| {
                anyhow!("unable to find a coin with enough to satisfy request for {amount} Nanos")
            })?;

        let gas_data = GasPayment {
            objects: vec![object.object_ref()],
            owner: sender,
            price: self.reference_gas_price(),
            budget: NANOS_PER_IOTA,
        };

        let pt = {
            let mut builder =
                iota_types::programmable_transaction_builder::ProgrammableTransactionBuilder::new();
            builder.transfer_iota(address, Some(amount));
            builder.finish()
        };

        let kind = TransactionKind::Programmable(pt);
        let tx = iota_sdk_types::Transaction::new_with_gas_data(kind, sender, gas_data);
        let tx = TransactionEnvelope::from_data_and_signer(tx, vec![&key]);

        self.execute_transaction(tx).map(|x| x.0)
    }

    pub fn set_data_ingestion_path(&self, data_ingestion_path: PathBuf) {
        let checkpoint = {
            let mut inner = self.inner.write().unwrap();
            inner.data_ingestion_path = Some(data_ingestion_path);
            let checkpoint = inner.store.get_checkpoint_by_sequence_number(0).unwrap();
            let contents = inner
                .store
                .get_checkpoint_contents_by_digest(&checkpoint.contents_digest);
            (checkpoint, contents)
        };
        // Release lock before expensive data ingestion operation
        if let (checkpoint, Some(contents)) = checkpoint {
            self.process_data_ingestion(checkpoint, contents).unwrap();
        }
    }

    /// Overrides the next checkpoint number indirectly by setting the previous
    /// checkpoint's number to checkpoint_number - 1. This ensures the next
    /// generated checkpoint has the exact sequence number provided. This
    /// can be useful to generate checkpoints with specific sequence
    /// numbers. Monotonicity of checkpoint numbers is enforced strictly.
    pub fn override_next_checkpoint_number(&self, number: CheckpointSequenceNumber) {
        let mut inner = self.inner.write().unwrap();
        let committee = CommitteeWithKeys::new(&inner.keystore, inner.epoch_state.committee());
        inner
            .checkpoint_builder
            .override_next_checkpoint_number(number, &committee);
    }

    /// Process data ingestion without holding the inner lock.
    /// This version should be used when you don't already hold the lock.
    fn process_data_ingestion(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> anyhow::Result<()> {
        let path = self.inner.read().unwrap().data_ingestion_path.clone();
        if let Some(data_path) = path {
            let file_name = format!("{}.chk", checkpoint.sequence_number);
            let checkpoint_data = self.try_get_checkpoint_data(checkpoint, checkpoint_contents)?;
            std::fs::create_dir_all(&data_path)?;
            let blob = Blob::encode(&checkpoint_data, BlobEncoding::Bcs)?;
            std::fs::write(data_path.join(file_name), blob.to_bytes())?;
        }
        Ok(())
    }
}

pub struct CommitteeWithKeys {
    keystore: KeyStore,
    committee: Committee,
}

impl CommitteeWithKeys {
    fn new(keystore: &KeyStore, committee: &Committee) -> Self {
        Self {
            keystore: keystore.clone(),
            committee: committee.clone(),
        }
    }

    pub fn keystore(&self) -> &KeyStore {
        &self.keystore
    }
}

impl ValidatorKeypairProvider for CommitteeWithKeys {
    fn get_validator_key(&self, name: &AuthorityName) -> &dyn Signer<AuthoritySignature> {
        self.keystore.validator(name).unwrap()
    }

    fn get_committee(&self) -> &Committee {
        &self.committee
    }
}

impl<T, V: store::SimulatorStore> ObjectStore for Simulacrum<T, V> {
    fn try_get_object(
        &self,
        object_id: &ObjectId,
    ) -> Result<Option<Object>, iota_types::storage::error::Error> {
        self.with_store(|store| store.try_get_object(object_id))
    }

    fn try_get_object_by_key(
        &self,
        object_id: &ObjectId,
        version: VersionNumber,
    ) -> Result<Option<Object>, iota_types::storage::error::Error> {
        self.with_store(|store| store.try_get_object_by_key(object_id, version))
    }
}

impl<T, V: store::SimulatorStore> ReadStore for Simulacrum<T, V> {
    fn try_get_committee(
        &self,
        epoch: iota_types::committee::EpochId,
    ) -> iota_types::storage::error::Result<Option<std::sync::Arc<Committee>>> {
        self.with_store(|store| store.try_get_committee(epoch))
    }

    fn try_get_latest_checkpoint(&self) -> iota_types::storage::error::Result<VerifiedCheckpoint> {
        Ok(self.with_store(|store| store.get_highest_checkpoint().unwrap()))
    }

    fn try_get_latest_epoch_id(&self) -> iota_types::storage::error::Result<EpochId> {
        Ok(self.inner.read().unwrap().epoch_state.epoch())
    }

    fn try_get_highest_verified_checkpoint(
        &self,
    ) -> iota_types::storage::error::Result<VerifiedCheckpoint> {
        Ok(self.with_store(|store| store.get_highest_checkpoint().unwrap()))
    }

    fn try_get_highest_synced_checkpoint(
        &self,
    ) -> iota_types::storage::error::Result<VerifiedCheckpoint> {
        Ok(self.with_store(|store| store.get_highest_checkpoint().unwrap()))
    }

    fn try_get_lowest_available_checkpoint(
        &self,
    ) -> iota_types::storage::error::Result<iota_types::messages_checkpoint::CheckpointSequenceNumber>
    {
        // TODO wire this up to the underlying sim store, for now this will work since
        // we never prune the sim store
        Ok(0)
    }

    fn try_get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> iota_types::storage::error::Result<Option<VerifiedCheckpoint>> {
        Ok(self.with_store(|store| store.get_checkpoint_by_digest(digest)))
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        sequence_number: iota_types::messages_checkpoint::CheckpointSequenceNumber,
    ) -> iota_types::storage::error::Result<Option<VerifiedCheckpoint>> {
        Ok(self.with_store(|store| store.get_checkpoint_by_sequence_number(sequence_number)))
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> iota_types::storage::error::Result<Option<CheckpointContents>> {
        Ok(self.with_store(|store| store.get_checkpoint_contents_by_digest(digest)))
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: iota_types::messages_checkpoint::CheckpointSequenceNumber,
    ) -> iota_types::storage::error::Result<Option<CheckpointContents>> {
        Ok(self.with_store(|store| {
            store
                .get_checkpoint_by_sequence_number(sequence_number)
                .and_then(|checkpoint| {
                    store.get_checkpoint_contents_by_digest(&checkpoint.contents_digest)
                })
        }))
    }

    fn try_get_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> iota_types::storage::error::Result<Option<Arc<VerifiedTransaction>>> {
        Ok(self.with_store(|store| store.get_transaction(tx_digest)))
    }

    fn try_get_transaction_effects(
        &self,
        tx_digest: &TransactionDigest,
    ) -> iota_types::storage::error::Result<Option<TransactionEffects>> {
        Ok(self.with_store(|store| store.get_transaction_effects(tx_digest)))
    }

    fn try_get_events(
        &self,
        digest: &TransactionDigest,
    ) -> iota_types::storage::error::Result<Option<TransactionEvents>> {
        Ok(self.with_store(|store| store.get_events(digest)))
    }

    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: iota_types::messages_checkpoint::CheckpointSequenceNumber,
    ) -> iota_types::storage::error::Result<
        Option<iota_types::messages_checkpoint::FullCheckpointContents>,
    > {
        self.with_store(|store| {
            store
                .try_get_checkpoint_by_sequence_number(sequence_number)?
                .and_then(|chk| store.get_checkpoint_contents_by_digest(&chk.contents_digest))
                .map_or(Ok(None), |contents| {
                    iota_types::messages_checkpoint::FullCheckpointContents::try_from_checkpoint_contents(
                        store,
                        contents,
                    )
                })
        })
    }

    fn try_get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> iota_types::storage::error::Result<
        Option<iota_types::messages_checkpoint::FullCheckpointContents>,
    > {
        self.with_store(|store| {
            store.get_checkpoint_contents_by_digest(digest)
            .map_or(Ok(None), |contents| {
                iota_types::messages_checkpoint::FullCheckpointContents::try_from_checkpoint_contents(
                    store,
                    contents,
                )
            })
        })
    }
}

impl<T: Send + Sync, V: store::SimulatorStore + Send + Sync> GrpcStateReader for Simulacrum<T, V> {
    fn get_lowest_available_checkpoint_objects(
        &self,
    ) -> iota_types::storage::error::Result<CheckpointSequenceNumber> {
        Ok(0)
    }

    fn get_chain_identifier(
        &self,
    ) -> iota_types::storage::error::Result<iota_types::digests::ChainIdentifier> {
        Ok(self
            .with_store(|store| store.get_checkpoint_by_sequence_number(0))
            .expect("lowest available checkpoint should exist")
            .digest()
            .to_owned()
            .into())
    }

    fn get_epoch_last_checkpoint(
        &self,
        epoch_id: iota_types::committee::EpochId,
    ) -> iota_types::storage::error::Result<Option<VerifiedCheckpoint>> {
        Ok(self.with_store(|store| {
            store
                .get_last_checkpoint_of_epoch(epoch_id)
                .and_then(|seq| store.get_checkpoint_by_sequence_number(seq))
        }))
    }

    fn get_epoch_info(
        &self,
        epoch: iota_types::committee::EpochId,
    ) -> iota_types::storage::error::Result<Option<EpochInfoV2>> {
        Ok(self.with_store(|store| {
            let start_checkpoint_seq = if epoch != 0 {
                store
                    .get_last_checkpoint_of_epoch(epoch - 1)
                    .map(|seq| Some(seq + 1))
                    .unwrap_or(None)?
            } else {
                0
            };

            let start_checkpoint = store.get_checkpoint_by_sequence_number(start_checkpoint_seq)?;

            let system_state = self.get_system_state_for_epoch(epoch)?;

            Some(EpochInfoV2 {
                epoch,
                start_checkpoint: start_checkpoint_seq,
                start_timestamp_ms: start_checkpoint.data().timestamp_ms,
                system_state,
                // Simulacrum doesn't build the close-of-epoch proof, so the
                // derived `end_*` fields report `None`.
                epoch_close_proof: None,
            })
        }))
    }

    fn grpc_indexes(&self) -> Option<&dyn iota_node_storage::GrpcIndexes> {
        Some(self)
    }

    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> iota_types::storage::error::Result<Option<CheckpointSequenceNumber>> {
        Ok(self.with_store(|store| {
            let highest_seq = store
                .get_highest_checkpoint()
                .map(|cp| cp.sequence_number())?;

            for seq in (0..=highest_seq).rev() {
                if let Some(checkpoint) = store.get_checkpoint_by_sequence_number(seq) {
                    if let Some(contents) =
                        store.get_checkpoint_contents_by_digest(&checkpoint.contents_digest)
                    {
                        if contents
                            .iter()
                            .any(|exec_digests| exec_digests.transaction == *digest)
                        {
                            return Some(checkpoint.sequence_number());
                        }
                    }
                }
            }
            None
        }))
    }

    fn get_struct_layout(
        &self,
        _: &StructTag,
    ) -> iota_types::storage::error::Result<Option<move_core_types::annotated_value::MoveTypeLayout>>
    {
        Ok(None)
    }
}

impl<T: Send + Sync, V: store::SimulatorStore + Send + Sync> Simulacrum<T, V> {
    fn get_system_state_for_epoch(&self, epoch: u64) -> Option<IotaSystemState> {
        self.with_store(|store| {
            if let Some(historical_state) = store.get_system_state_by_epoch(epoch) {
                return Some(historical_state.clone());
            }
            let current_system_state = store.get_system_state();
            if epoch == current_system_state.epoch() {
                return Some(current_system_state);
            }
            None
        })
    }
}

impl<T: Send + Sync, V: store::SimulatorStore + Send + Sync> GrpcIndexes for Simulacrum<T, V> {
    fn account_owned_objects_info_iter(
        &self,
        _owner: Address,
        _cursor: Option<&iota_types::storage::OwnedObjectCursor>,
        _object_type: Option<StructTag>,
    ) -> iota_types::storage::error::Result<
        Box<dyn Iterator<Item = iota_types::storage::OwnedObjectIteratorItem> + '_>,
    > {
        Ok(Box::new(std::iter::empty()))
    }

    fn dynamic_field_iter(
        &self,
        _parent: iota_sdk_types::ObjectId,
        _cursor: Option<iota_sdk_types::ObjectId>,
    ) -> iota_types::storage::error::Result<
        Box<
            dyn Iterator<
                    Item = Result<
                        iota_types::storage::DynamicFieldKey,
                        typed_store_error::TypedStoreError,
                    >,
                > + '_,
        >,
    > {
        Ok(Box::new(std::iter::empty()))
    }

    fn get_coin_info(
        &self,
        _coin_type: &StructTag,
    ) -> iota_types::storage::error::Result<Option<iota_types::storage::CoinInfo>> {
        Ok(None)
    }

    fn account_key_iter(
        &self,
        _public_key: &iota_types::move_public_key::MovePublicKey,
        _cursor: Option<iota_sdk_types::ObjectId>,
    ) -> iota_types::storage::error::Result<
        Box<dyn Iterator<Item = iota_types::storage::AccountKeyIteratorItem> + '_>,
    > {
        Ok(Box::new(std::iter::empty()))
    }

    fn indexed_checkpoint(
        &self,
    ) -> iota_types::storage::error::Result<
        Option<iota_types::messages_checkpoint::CheckpointSequenceNumber>,
    > {
        Ok(self.with_store(|store| {
            store
                .get_highest_checkpoint()
                .map(|checkpoint| checkpoint.sequence_number())
        }))
    }

    fn package_versions_iter(
        &self,
        _original_package_id: iota_sdk_types::ObjectId,
        _cursor: Option<u64>,
    ) -> iota_types::storage::error::Result<
        Box<dyn Iterator<Item = iota_types::storage::PackageVersionIteratorItem> + '_>,
    > {
        Ok(Box::new(std::iter::empty()))
    }

    fn get_display_fields(
        &self,
        _object_type: &StructTag,
    ) -> iota_types::storage::error::Result<Option<Vec<(String, String)>>> {
        Ok(None)
    }
}

impl Simulacrum {
    /// Generate a random transfer transaction.
    /// TODO: This is here today to make it easier to write tests. But we should
    /// utilize all the existing code for generating transactions in
    /// iota-test-transaction-builder by defining a trait
    /// that both WalletContext and Simulacrum implement. Then we can remove
    /// this function.
    pub fn transfer_txn(&self, recipient: Address) -> (TransactionEnvelope, u64) {
        let (sender, key) = self.with_keystore(|keystore| {
            let (s, k) = keystore.accounts().next().unwrap();
            (*s, k.clone())
        });

        let (object, gas_coin_value) = self.with_store(|store| {
            let object = store
                .owned_objects(sender)
                .find(|object| object.is_gas_coin())
                .unwrap();
            let gas_coin = GasCoin::try_from(object).unwrap();
            (object.clone(), gas_coin.value())
        });
        let transfer_amount = gas_coin_value / 2;

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.transfer_iota(recipient, Some(transfer_amount));
            builder.finish()
        };

        let kind = TransactionKind::Programmable(pt);
        let gas_data = GasPayment {
            objects: vec![object.object_ref()],
            owner: sender,
            price: self.reference_gas_price(),
            budget: 1_000_000_000,
        };
        let tx = Transaction::new_with_gas_data(kind, sender, gas_data);
        let tx = TransactionEnvelope::from_data_and_signer(tx, vec![&key]);
        (tx, transfer_amount)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use iota_types::{
        effects::TransactionEffectsAPI,
        error::IotaError,
        gas_coin::GasCoin,
        transaction::TransactionAPI,
        transaction_executor::VmChecks,
        utils::{assert_size_limit_err, ptb_above_max_tx_size},
    };
    use rand::{SeedableRng, rngs::StdRng};

    use super::*;

    #[test]
    fn deterministic_genesis() {
        let rng = StdRng::from_seed([9; 32]);
        let chain1 = Simulacrum::new_with_rng(rng);
        let genesis_checkpoint_digest1 = chain1
            .with_store(|store| *store.get_checkpoint_by_sequence_number(0).unwrap().digest());

        let rng = StdRng::from_seed([9; 32]);
        let chain2 = Simulacrum::new_with_rng(rng);
        let genesis_checkpoint_digest2 = chain2
            .with_store(|store| *store.get_checkpoint_by_sequence_number(0).unwrap().digest());

        assert_eq!(genesis_checkpoint_digest1, genesis_checkpoint_digest2);

        // Ensure the committees are different when using different seeds
        let rng = StdRng::from_seed([0; 32]);
        let chain3 = Simulacrum::new_with_rng(rng);

        let committee1 = chain1.with_store(|store| store.get_committee_by_epoch(0).cloned());
        let committee3 = chain3.with_store(|store| store.get_committee_by_epoch(0).cloned());
        assert_ne!(committee1, committee3);
    }

    #[test]
    fn simple() {
        let steps = 10;
        let sim = Simulacrum::new();

        let start_time_ms = sim.with_store(|store| {
            let clock = store.get_clock();
            println!("clock: {clock:#?}");
            clock.timestamp_ms
        });

        for _ in 0..steps {
            sim.advance_clock(Duration::from_millis(1));
            sim.create_checkpoint();
            sim.with_store(|store| {
                let clock = store.get_clock();
                println!("clock: {clock:#?}");
            });
        }
        let end_time_ms = sim.with_store(|store| store.get_clock().timestamp_ms);
        assert_eq!(end_time_ms - start_time_ms, steps);
        sim.with_store(|store| {
            dbg!(store.get_highest_checkpoint());
        });
    }

    #[test]
    fn advance_epoch_creates_deny_rules_object() {
        let sim = Simulacrum::new();

        assert!(sim.with_store(|store| {
            store
                .get_object(&iota_types::IOTA_TRANSACTION_DENY_RULES_OBJECT_ID)
                .is_none()
        }));

        sim.advance_epoch(true);

        let object = sim
            .with_store(|store| {
                store
                    .get_object(&iota_types::IOTA_TRANSACTION_DENY_RULES_OBJECT_ID)
                    .cloned()
            })
            .expect("the TransactionDenyRules object must exist after the create");
        assert!(object.owner().is_shared());
    }

    /// The full deny rule state read back by walking the object's
    /// `LinkedTable`s matches the deltas applied through real execution.
    #[test]
    fn walked_object_state_matches_applied_deltas() {
        use std::collections::BTreeSet;

        use iota_sdk_types::TransactionDenyRulesUpdate;
        use iota_types::transaction_deny_rules::{
            get_transaction_deny_rules, get_transaction_deny_rules_obj_initial_shared_version,
        };

        let sim = Simulacrum::new();
        sim.advance_epoch(true);

        let initial_shared_version = sim
            .with_store(|store| get_transaction_deny_rules_obj_initial_shared_version(store))
            .unwrap()
            .expect("object must exist after the create");

        let denied_address = Address::new([0xAA; 32]);
        let removed_address = Address::new([0xBB; 32]);
        let denied_package = ObjectId::new([0x2B; 32]);
        let update = |round, added_addresses: BTreeSet<Address>, removed_addresses| {
            VerifiedTransaction::new_transaction_deny_rules_update(TransactionDenyRulesUpdate {
                epoch: 1,
                round,
                added_addresses,
                removed_addresses,
                added_objects: BTreeSet::new(),
                removed_objects: BTreeSet::new(),
                added_packages: [denied_package].into(),
                removed_packages: BTreeSet::new(),
                package_publish_disabled: false,
                package_upgrade_disabled: false,
                shared_object_disabled: true,
                user_transaction_disabled: false,
                receiving_objects_disabled: false,
                move_authenticator_disabled: false,
                deny_rules_obj_initial_shared_version: initial_shared_version,
            })
        };

        // Two entries in, then one removed again: the walk crosses re-linked
        // nodes, not just appended ones.
        let (_, error) = sim
            .execute_transaction(
                update(0, [denied_address, removed_address].into(), BTreeSet::new()).into(),
            )
            .unwrap();
        assert!(error.is_none());
        let (_, error) = sim
            .execute_transaction(update(1, BTreeSet::new(), [removed_address].into()).into())
            .unwrap();
        assert!(error.is_none());

        let walked = sim
            .with_store(|store| get_transaction_deny_rules(store))
            .unwrap()
            .expect("object must exist");
        assert_eq!(walked.denied_addresses, [denied_address].into());
        assert!(walked.denied_objects.is_empty());
        assert_eq!(walked.denied_packages, [denied_package].into());
        assert!(walked.shared_object_disabled);
        assert!(!walked.user_transaction_disabled);
    }

    /// A chunk at the `deny_rule_update_max_entries_per_tx` ceiling executes:
    /// all additions and all removals, which stress different limits (new
    /// object ids and event size vs the store entries touched by re-linking).
    #[test]
    fn deny_rule_update_executes_at_the_chunk_ceiling() {
        use std::collections::BTreeSet;

        use iota_sdk_types::TransactionDenyRulesUpdate;
        use iota_types::transaction_deny_rules::{
            get_transaction_deny_rules, get_transaction_deny_rules_obj_initial_shared_version,
        };

        const CEILING: u64 = 2048;

        let _guard =
            iota_protocol_config::ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
                config.set_deny_rule_update_max_entries_per_tx_for_testing(CEILING);
                config
            });
        let sim = Simulacrum::new();
        sim.advance_epoch(true);

        let initial_shared_version = sim
            .with_store(|store| get_transaction_deny_rules_obj_initial_shared_version(store))
            .unwrap()
            .expect("object must exist after the create");

        let addresses: BTreeSet<Address> = (0..CEILING)
            .map(|i| {
                let mut bytes = [0u8; 32];
                bytes[..8].copy_from_slice(&i.to_be_bytes());
                Address::new(bytes)
            })
            .collect();
        let update = |round, added_addresses, removed_addresses| {
            VerifiedTransaction::new_transaction_deny_rules_update(TransactionDenyRulesUpdate {
                epoch: 1,
                round,
                added_addresses,
                removed_addresses,
                added_objects: BTreeSet::new(),
                removed_objects: BTreeSet::new(),
                added_packages: BTreeSet::new(),
                removed_packages: BTreeSet::new(),
                package_publish_disabled: false,
                package_upgrade_disabled: false,
                shared_object_disabled: false,
                user_transaction_disabled: false,
                receiving_objects_disabled: false,
                move_authenticator_disabled: false,
                deny_rules_obj_initial_shared_version: initial_shared_version,
            })
        };

        let (_, error) = sim
            .execute_transaction(update(0, addresses.clone(), BTreeSet::new()).into())
            .unwrap();
        assert!(error.is_none());
        let walked = sim
            .with_store(|store| get_transaction_deny_rules(store))
            .unwrap()
            .expect("object must exist");
        assert_eq!(walked.denied_addresses.len(), CEILING as usize);

        let (_, error) = sim
            .execute_transaction(update(1, BTreeSet::new(), addresses).into())
            .unwrap();
        assert!(error.is_none());
        let walked = sim
            .with_store(|store| get_transaction_deny_rules(store))
            .unwrap()
            .expect("object must exist");
        assert!(walked.denied_addresses.is_empty());
    }

    #[test]
    fn simple_epoch() {
        let steps = 10;
        let sim = Simulacrum::new();

        let start_epoch = sim.with_store(|store| store.get_highest_checkpoint().unwrap().epoch);
        for i in 0..steps {
            sim.advance_epoch(false);
            sim.advance_clock(Duration::from_millis(1));
            sim.create_checkpoint();
            println!("{i}");
        }
        let end_epoch = sim.with_store(|store| store.get_highest_checkpoint().unwrap().epoch);
        assert_eq!(end_epoch - start_epoch, steps);
        sim.with_store(|store| {
            dbg!(store.get_highest_checkpoint());
        });
    }

    #[test]
    fn transfer() {
        let sim = Simulacrum::new();
        let recipient = Address::random();
        let (tx, transfer_amount) = sim.transfer_txn(recipient);

        let gas_id = tx.data().transaction().gas_data().objects[0].object_id;
        let effects = sim.execute_transaction(tx).unwrap().0;
        let gas_summary = effects.gas_cost_summary();
        let gas_paid = gas_summary.net_gas_usage();

        sim.with_store(|store| {
            assert_eq!(
                (transfer_amount as i64 - gas_paid) as u64,
                store::SimulatorStore::get_object(store, &gas_id)
                    .and_then(|object| GasCoin::try_from(&object).ok())
                    .unwrap()
                    .value()
            );

            assert_eq!(
                transfer_amount,
                store
                    .owned_objects(recipient)
                    .next()
                    .and_then(|object| GasCoin::try_from(object).ok())
                    .unwrap()
                    .value()
            );
        });

        let checkpoint = sim.create_checkpoint();

        assert_eq!(&checkpoint.epoch_rolling_gas_cost_summary, gas_summary);
        assert_eq!(checkpoint.network_total_transactions, 2); // genesis + 1 txn
    }

    /// A dependent of a failed transaction executes without running any
    /// command. A dependent of a transaction that has not executed is
    /// simulated as if that transaction succeeded, and rejected at execution.
    #[test]
    fn transaction_dependency() {
        use iota_protocol_config::ProtocolConfig;
        use iota_sdk_types::{ExecutionStatus, TransactionExpiration};
        use iota_types::error::UserInputError;

        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_transaction_dependencies_for_testing(true);
            config
        });
        let sim = Simulacrum::new();
        let (sender, key) = sim.with_keystore(|keystore| {
            let (sender, key) = keystore.accounts().next().unwrap();
            (*sender, key.clone())
        });
        let transfer = |amount: u64, dependency: Option<TransactionDigest>| {
            let gas = sim.with_store(|store| {
                store
                    .owned_objects(sender)
                    .find(|object| object.is_gas_coin())
                    .unwrap()
                    .object_ref()
            });
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.transfer_iota(Address::random(), Some(amount));
            if let Some(dependency) = dependency {
                builder.transaction_dependency(dependency);
            }
            let gas_data = GasPayment {
                objects: vec![gas],
                owner: sender,
                price: sim.reference_gas_price(),
                budget: 1_000_000_000,
            };
            let mut transaction = Transaction::new_with_gas_data(
                TransactionKind::Programmable(builder.finish()),
                sender,
                gas_data,
            );
            if let (Some(_), Transaction::V1(transaction)) = (dependency, &mut transaction) {
                transaction.expiration = TransactionExpiration::Epoch(0);
            }
            TransactionEnvelope::from_data_and_signer(transaction, vec![&key])
        };

        let failing = transfer(u64::MAX, None);
        let failing_digest = *failing.digest();
        let (effects, _) = sim.execute_transaction(failing).unwrap();
        assert!(!effects.status().is_success(), "{effects:?}");

        let (effects, _) = sim
            .execute_transaction(transfer(1, Some(failing_digest)))
            .unwrap();
        assert_eq!(
            effects.status(),
            &ExecutionStatus::Failure {
                error: iota_sdk_types::ExecutionError::TransactionDependencyFailed {
                    dependency: failing_digest
                },
                command: None,
            }
        );
        assert!(effects.dependencies().contains(&failing_digest));

        let unknown = TransactionDigest::random();
        let simulated = sim
            .simulate_transaction(
                transfer(1, Some(unknown)).data().transaction().clone(),
                VmChecks::Enabled,
            )
            .unwrap();
        assert!(
            simulated.effects.status().is_success(),
            "{:?}",
            simulated.effects
        );
        let error = sim
            .execute_transaction(transfer(1, Some(unknown)))
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<IotaError>(),
                Some(IotaError::UserInput {
                    error: UserInputError::TransactionDependencyNotFound { digest }
                }) if *digest == unknown
            ),
            "{error:?}"
        );
    }

    /// A system transaction kind is rejected under both check modes.
    ///
    /// Simulating one would run it outside the sequencing that gives it
    /// meaning, and the shared input checks treat a system transaction as
    /// exempt from the gas and object rules rather than rejecting it, so the
    /// entry point is where this belongs — as it is on the node and in the SDK.
    #[test]
    fn simulate_rejects_system_transactions() {
        use iota_types::{error::IotaError, transaction_executor::VmChecks};

        let sim = Simulacrum::new();
        let (tx, _) = sim.transfer_txn(Address::random());
        let mut transaction = tx.data().transaction().clone();
        *transaction.kind_mut() = TransactionKind::EndOfEpoch(vec![]);

        for checks in [VmChecks::Enabled, VmChecks::Disabled] {
            let Err(error) = sim.simulate_transaction(transaction.clone(), checks) else {
                panic!("{checks:?} must not simulate a system transaction");
            };
            assert!(
                matches!(error, IotaError::UnsupportedFeature { .. }),
                "unexpected error for {checks:?}: {error:?}"
            );
        }
    }

    /// An owned input object whose owner is not the sender is rejected under
    /// [`VmChecks::Enabled`] and accepted under [`VmChecks::Disabled`].
    #[test]
    fn simulate_distinguishes_owned_input_owner_by_check_mode() {
        use iota_sdk_types::ExecutionStatus;
        use iota_types::{
            error::{IotaError, UserInputError},
            transaction::CallArg,
            transaction_executor::VmChecks,
        };

        let sim = Simulacrum::new();
        let (sender, other) = sim.with_keystore(|keystore| {
            let mut accounts = keystore.accounts();
            let (sender, _) = accounts.next().unwrap();
            let (other, _) = accounts.next().unwrap();
            (*sender, *other)
        });

        let (foreign_object, gas_object) = sim.with_store(|store| {
            let foreign = store
                .owned_objects(other)
                .find(|object| object.is_gas_coin())
                .unwrap()
                .clone();
            let gas = store
                .owned_objects(sender)
                .find(|object| object.is_gas_coin())
                .unwrap()
                .clone();
            (foreign, gas)
        });

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder
                .input(CallArg::ImmutableOrOwned(foreign_object.object_ref()))
                .unwrap();
            builder.transfer_iota(Address::random(), Some(1000));
            builder.finish()
        };
        let kind = TransactionKind::Programmable(pt);
        let gas_data = GasPayment {
            objects: vec![gas_object.object_ref()],
            owner: sender,
            price: sim.reference_gas_price(),
            budget: 1_000_000_000,
        };
        let transaction = Transaction::new_with_gas_data(kind, sender, gas_data);

        let Err(error) = sim.simulate_transaction(transaction.clone(), VmChecks::Enabled) else {
            panic!("a dry run must reject an owned input owned by a different address");
        };
        assert!(
            matches!(
                error,
                IotaError::UserInput {
                    error: UserInputError::IncorrectUserSignature { .. }
                }
            ),
            "unexpected error: {error:?}"
        );

        let result = sim
            .simulate_transaction(transaction, VmChecks::Disabled)
            .expect("a dev inspect must accept an owned input owned by a different address");
        assert_eq!(result.effects.status(), &ExecutionStatus::Success);
    }

    #[test]
    fn simulate_rejects_a_transaction_above_the_size_limit() {
        let sim = Simulacrum::new();
        let pt = {
            let inner = sim.inner.read().unwrap();
            ptb_above_max_tx_size(inner.epoch_state.protocol_config())
        };
        let transaction =
            Transaction::new_programmable(Address::random(), vec![], pt, 10_000_000, 1000);

        let Err(err) = sim.simulate_transaction(transaction, VmChecks::Enabled) else {
            panic!("a transaction above the size limit must be rejected");
        };
        let IotaError::UserInput { error } = &err else {
            panic!("got {err:?}");
        };
        assert_size_limit_err(error, "serialized transaction size exceeded maximum");
    }
}
