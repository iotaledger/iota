// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use iota_protocol_config::{
    Chain, PerObjectCongestionControlMode, ProtocolConfig, ProtocolVersion,
};
use iota_sdk_types::{
    Address, CommandArgumentError, ExecutionError as ExecutionFailureStatus,
    ExecutionError::{InputObjectDeleted, SharedObjectOperationNotAllowed},
    ObjectId, ObjectReference, ProgrammableTransaction, SharedObjectReference, TransactionDigest,
    TransactionEffects, Version,
};
use iota_types::{
    committee::EpochId,
    crypto::{AccountPrivateKey, get_key_pair},
    effects::TransactionEffectsAPI,
    error::{ExecutionError, IotaError, UserInputError},
    executable_transaction::VerifiedExecutableTransaction,
    messages_consensus::ConsensusTransaction,
    object::Object,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{
        CallArg, TEST_ONLY_GAS_UNIT_FOR_PUBLISH, TransactionEnvelope, VerifiedCertificate,
    },
};

use crate::{
    authority::{
        AuthorityState, ExecutionEnv,
        authority_test_utils::execute_sequenced_certificate_to_effects,
        authority_tests::{
            build_programmable_transaction, certify_shared_obj_transaction_no_execution,
            enqueue_all_and_execute_all, execute_programmable_transaction,
        },
        move_integration_tests::build_and_publish_test_package,
        shared_object_version_manager::{AssignedVersions, Schedulable},
        test_authority_builder::TestAuthorityBuilder,
    },
    checkpoints::CheckpointServiceNoop,
    consensus_handler::SequencedConsensusTransaction,
    execution_scheduler::ExecutionSchedulerAPI,
    move_call,
};

pub struct TestRunner {
    pub sender: Address,
    pub sender_key: AccountPrivateKey,
    pub gas_object_ids: Vec<ObjectId>,
    pub authority_state: Arc<AuthorityState>,
    pub package: ObjectReference,
}

impl TestRunner {
    pub async fn new(base_package_name: &str) -> Self {
        Self::new_with_protocol_config(
            base_package_name,
            ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown),
        )
        .await
    }

    /// [`Self::new`] without per-object and execution-worker congestion
    /// control, so a commit schedules its transactions in consensus order.
    pub async fn new_without_congestion_control(base_package_name: &str) -> Self {
        let mut protocol_config =
            ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        protocol_config.disable_max_concurrent_execution_workers_for_testing();
        protocol_config.set_per_object_congestion_control_mode_for_testing(
            PerObjectCongestionControlMode::None,
        );
        Self::new_with_protocol_config(base_package_name, protocol_config).await
    }

    async fn new_with_protocol_config(
        base_package_name: &str,
        protocol_config: ProtocolConfig,
    ) -> Self {
        telemetry_subscribers::init_for_testing();
        let (sender, sender_key): (_, AccountPrivateKey) = get_key_pair();

        let authority_state = TestAuthorityBuilder::new()
            .with_protocol_config(protocol_config)
            .build()
            .await;

        let mut gas_object_ids = vec![];
        for _ in 0..24 {
            let gas_object_id = ObjectId::random();
            let gas_object = Object::with_id_owner_for_testing(gas_object_id, sender);
            authority_state.insert_genesis_object(gas_object);
            gas_object_ids.push(gas_object_id);
        }

        let package = build_and_publish_test_package(
            &authority_state,
            &sender,
            &sender_key,
            &gas_object_ids[0],
            base_package_name,
            false,
        )
        .await;

        Self {
            sender,
            sender_key,
            gas_object_ids,
            authority_state,
            package,
        }
    }

    pub async fn create_shared_object(&mut self) -> TransactionEffects {
        self.execute_owned_transaction({
            let mut builder = ProgrammableTransactionBuilder::new();
            move_call! {
                builder,
                (self.package.object_id)::o2::create()
            };
            builder.finish()
        })
        .await
    }

    pub async fn create_owned_object(&mut self) -> TransactionEffects {
        self.execute_owned_transaction({
            let mut builder = ProgrammableTransactionBuilder::new();
            move_call! {
                builder,
                (self.package.object_id)::o2::create_owned()
            };
            builder.finish()
        })
        .await
    }

    pub fn get_object_latest_version(&mut self, obj_id: ObjectId) -> Version {
        self.authority_state
            .get_object_cache_reader()
            .get_latest_object_ref_or_tombstone(obj_id)
            .unwrap()
            .version
    }

    pub async fn mutate_n_times(
        &mut self,
        mut n: u64,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) {
        while n > 0 {
            let mutate_obj_tx = self
                .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
                .await;

            let (mutate_obj_cert, mutate_obj_cert_versions) = self
                .certify_shared_obj_transaction(mutate_obj_tx)
                .await
                .unwrap();

            let _ = self
                .execute_sequenced_certificate_to_effects(mutate_obj_cert, mutate_obj_cert_versions)
                .await
                .unwrap();

            n -= 1;
        }
    }

    pub async fn execute_owned_transaction(
        &mut self,
        pt: ProgrammableTransaction,
    ) -> TransactionEffects {
        execute_programmable_transaction(
            &self.authority_state,
            &self.gas_object_ids[0],
            &self.sender,
            &self.sender_key,
            pt,
            TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        )
        .await
        .unwrap()
    }

    pub async fn delete_shared_obj_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::consume_o2(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn delete_shared_obj_tx_immut(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                false,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::consume_o2(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn delete_shared_obj_with_owned_tx(
        &mut self,
        owned_obj: ObjectReference,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg_1 = object_transaction_builder
            .obj(CallArg::ImmutableOrOwned(owned_obj))
            .unwrap();
        let arg_2 = object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();

        move_call! {
            object_transaction_builder,
            (self.package.object_id)::o2::consume_with_owned(arg_1, arg_2)
        };
        let delete_obj_tx = object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn delete_shared_obj_with_shared_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
        shared_obj_id_2: ObjectId,
        initial_shared_version_2: Version,
    ) -> TransactionEnvelope {
        let mut object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg_1 = object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        // this one gets deleted
        let arg_2 = object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id_2,
                initial_shared_version_2,
                true,
            )))
            .unwrap();

        move_call! {
            object_transaction_builder,
            (self.package.object_id)::o2::consume_with_shared(arg_1, arg_2)
        };
        let delete_obj_tx = object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn mutate_shared_obj_with_owned_tx(
        &mut self,
        owned_obj: ObjectReference,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg_1 = delete_object_transaction_builder
            .obj(CallArg::ImmutableOrOwned(owned_obj))
            .unwrap();
        let arg_2 = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::mutate_with_owned(arg_1, arg_2)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn mutate_shared_obj_with_shared_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
        shared_obj_id_2: ObjectId,
        initial_shared_version_2: Version,
    ) -> TransactionEnvelope {
        let mut object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg_1 = object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        let arg_2 = object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id_2,
                initial_shared_version_2,
                true,
            )))
            .unwrap();

        move_call! {
            object_transaction_builder,
            (self.package.object_id)::o2::mutate_o2_with_shared(arg_1, arg_2)
        };
        let delete_obj_tx = object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn vec_delete_obj_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .make_obj_vec(vec![CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            ))])
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::vec_delete(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn mutate_and_read(
        &mut self,
        so1: (ObjectId, Version, bool),
        so2: (ObjectId, Version, bool),
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg1 = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                so1.0, so1.1, so1.2,
            )))
            .unwrap();
        let arg2 = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                so2.0, so2.1, so2.2,
            )))
            .unwrap();
        // If both mutable
        if so1.2 && so2.2 {
            move_call! {
                delete_object_transaction_builder,
                (self.package.object_id)::o2::mutate_and_mutate(arg1, arg2)
            };
        } else if !so1.2 && !so2.2 {
            move_call! {
                delete_object_transaction_builder,
                (self.package.object_id)::o2::read_and_read(arg1, arg2)
            };
        } else if so1.2 {
            move_call! {
                delete_object_transaction_builder,
                (self.package.object_id)::o2::read_and_write(arg2, arg1)
            };
        } else {
            move_call! {
                delete_object_transaction_builder,
                (self.package.object_id)::o2::read_and_write(arg1, arg2)
            };
        }
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn mutate_shared_obj_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::mutate_o2(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn read_shared_obj_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                false,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::read_o2(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn wrap_shared_obj_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::wrap_o2(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn transfer_to_single_owner_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::transfer_to_single_owner(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn freeze_shared_obj_tx(
        &mut self,
        shared_obj_id: ObjectId,
        initial_shared_version: Version,
    ) -> TransactionEnvelope {
        let mut delete_object_transaction_builder = ProgrammableTransactionBuilder::new();
        let arg = delete_object_transaction_builder
            .obj(CallArg::Shared(SharedObjectReference::new(
                shared_obj_id,
                initial_shared_version,
                true,
            )))
            .unwrap();
        move_call! {
            delete_object_transaction_builder,
            (self.package.object_id)::o2::freeze_o2(arg)
        };
        let delete_obj_tx = delete_object_transaction_builder.finish();
        let gas_id = self.gas_object_ids.pop().unwrap();
        self.create_signed_transaction_from_pt(delete_obj_tx, gas_id)
            .await
    }

    pub async fn create_signed_transaction_from_pt(
        &mut self,
        pt: ProgrammableTransaction,
        account_id: ObjectId,
    ) -> TransactionEnvelope {
        build_programmable_transaction(
            &self.authority_state,
            &account_id,
            &self.sender,
            &self.sender_key,
            pt,
            TEST_ONLY_GAS_UNIT_FOR_PUBLISH,
        )
        .await
        .unwrap()
    }

    pub async fn certify_shared_obj_transaction(
        &mut self,
        tx: TransactionEnvelope,
    ) -> Result<(VerifiedCertificate, AssignedVersions), IotaError> {
        certify_shared_obj_transaction_no_execution(&self.authority_state, tx).await
    }

    pub async fn enqueue_all_and_execute_all(
        &mut self,
        certificates: Vec<(VerifiedCertificate, ExecutionEnv)>,
    ) -> Result<Vec<TransactionEffects>, IotaError> {
        enqueue_all_and_execute_all(&self.authority_state, certificates).await
    }

    pub async fn execute_sequenced_certificate_to_effects(
        &mut self,
        certificate: VerifiedCertificate,
        assigned_versions: AssignedVersions,
    ) -> Result<(TransactionEffects, Option<ExecutionError>), IotaError> {
        execute_sequenced_certificate_to_effects(
            &self.authority_state,
            certificate,
            assigned_versions,
        )
        .await
    }

    pub fn object_exists_in_marker_table(
        &mut self,
        object_id: &ObjectId,
        version: &Version,
        epoch: EpochId,
    ) -> Option<TransactionDigest> {
        self.authority_state
            .get_object_cache_reader()
            .get_deleted_shared_object_previous_tx_digest(object_id, *version, epoch)
    }

    /// `K`, the protocol config's horizon distance: post-consensus validation
    /// at commit `C` reads the object state as of commit `C - K`.
    pub fn horizon_distance(&self) -> u64 {
        self.authority_state
            .epoch_store_for_testing()
            .protocol_config()
            .pcool_deterministic_validation_horizon_distance()
    }

    /// Sequences `transactions` as `UserTransactionV1` in the next consensus
    /// commit, as the P-COOL flow does, and returns the ones post-consensus
    /// validation kept, in execution order, with the shared object versions
    /// the commit assigned them. Every earlier commit counts as fully
    /// executed.
    pub async fn sequence_user_transactions(
        &mut self,
        transactions: &[TransactionEnvelope],
    ) -> Vec<(VerifiedExecutableTransaction, AssignedVersions)> {
        let sequenced = transactions
            .iter()
            .cloned()
            .map(|tx| {
                SequencedConsensusTransaction::new_test(ConsensusTransaction::new_user_transaction(
                    tx,
                ))
            })
            .collect();
        let (scheduled, assigned_versions) = self
            .authority_state
            .epoch_store_for_testing()
            .process_consensus_transactions_for_tests(
                sequenced,
                &Arc::new(CheckpointServiceNoop {}),
                self.authority_state.get_object_cache_reader().as_ref(),
                &self.authority_state.metrics,
                true,
                &self.authority_state,
            )
            .await
            .unwrap();
        let mut assigned_versions = assigned_versions.into_map();
        scheduled
            .into_iter()
            .map(|schedulable| {
                let executable = schedulable
                    .as_tx()
                    .expect("a commit of user transactions schedules only transactions")
                    .clone();
                let versions = assigned_versions
                    .remove(&executable.key())
                    .unwrap_or_default();
                (executable, versions)
            })
            .collect()
    }

    /// [`Self::sequence_user_transactions`] of transactions the commit must
    /// keep, all of them and in the given order.
    pub async fn sequence_kept<const N: usize>(
        &mut self,
        transactions: [TransactionEnvelope; N],
    ) -> [(VerifiedExecutableTransaction, AssignedVersions); N] {
        let kept = self.sequence_user_transactions(&transactions).await;
        assert_eq!(
            kept.iter()
                .map(|(executable, _)| *executable.digest())
                .collect::<Vec<_>>(),
            transactions
                .iter()
                .map(|tx| *tx.digest())
                .collect::<Vec<_>>(),
            "the commit must keep every transaction in order"
        );
        kept.try_into()
            .unwrap_or_else(|_| unreachable!("the lengths were just compared"))
    }

    /// Sequences `count` consensus commits without transactions.
    pub async fn sequence_empty_commits(&mut self, count: u64) {
        for _ in 0..count {
            assert!(self.sequence_user_transactions(&[]).await.is_empty());
        }
    }

    /// Sequences enough empty commits that every transaction executed so far
    /// is at or below the horizon of the next commit. The setup executes its
    /// transactions in commits of their own, and validation does not see what
    /// a commit above the horizon produced.
    pub async fn sequence_past_setup(&mut self) {
        self.sequence_empty_commits(self.horizon_distance()).await;
    }

    /// Executes a transaction the commit kept, with the versions it assigned.
    pub fn execute_kept(
        &mut self,
        (executable, assigned_versions): (VerifiedExecutableTransaction, AssignedVersions),
    ) -> (TransactionEffects, Option<ExecutionError>) {
        self.authority_state
            .try_execute_immediately(
                &executable,
                ExecutionEnv::new().with_assigned_versions(assigned_versions),
                &self.authority_state.epoch_store_for_testing(),
            )
            .unwrap()
    }

    /// Hands the transactions the commit kept to the execution scheduler,
    /// which runs each one once its inputs are available, and returns their
    /// effects in the same order.
    pub async fn enqueue_kept_and_execute_all(
        &mut self,
        kept: impl IntoIterator<Item = (VerifiedExecutableTransaction, AssignedVersions)>,
    ) -> Vec<TransactionEffects> {
        let (schedulables, digests): (Vec<_>, Vec<_>) = kept
            .into_iter()
            .map(|(executable, assigned_versions)| {
                let digest = *executable.digest();
                (
                    (
                        Schedulable::Transaction(executable),
                        ExecutionEnv::new().with_assigned_versions(assigned_versions),
                    ),
                    digest,
                )
            })
            .unzip();
        self.authority_state.execution_scheduler().enqueue(
            schedulables,
            &self.authority_state.epoch_store_for_testing(),
        );
        tokio::time::timeout(
            Duration::from_secs(10),
            self.authority_state
                .get_transaction_cache_reader()
                .try_notify_read_executed_effects("", &digests),
        )
        .await
        .expect("every kept transaction must execute")
        .unwrap()
    }

    /// Checks that the commit dropped the transaction `digest` because the
    /// shared object `object_id` was deleted at or below its horizon.
    pub async fn assert_dropped_at_the_commit(
        &self,
        digest: TransactionDigest,
        object_id: ObjectId,
    ) {
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            self.authority_state
                .epoch_store_for_testing()
                .notify_read_dropped_digests(digest),
        )
        .await
        .expect("the commit must have dropped the transaction");
        assert_eq!(
            error,
            UserInputError::InputObjectNotAvailableAtCommit {
                object_id,
                version: None,
            }
            .into()
        );
    }

    /// Sequences `at_deletion`, which deletes `object_id`, in commit `D` and
    /// executes them in order. Then sequences `before_horizon` in commit
    /// `D + K - 1`, the last commit whose horizon is below `D`, so validation
    /// does not see the deletion and keeps them, and `at_horizon` in commit
    /// `D + K`, which drops it because the deletion is at its horizon. Returns
    /// the outcomes of commit `D` and the kept transactions of commit
    /// `D + K - 1`, for the caller to execute.
    pub async fn sequence_around_the_deletion_horizon<const N: usize, const M: usize>(
        &mut self,
        object_id: ObjectId,
        at_deletion: [TransactionEnvelope; N],
        before_horizon: [TransactionEnvelope; M],
        at_horizon: TransactionEnvelope,
    ) -> (
        [(TransactionEffects, Option<ExecutionError>); N],
        [(VerifiedExecutableTransaction, AssignedVersions); M],
    ) {
        let kept = self.sequence_kept(at_deletion).await;
        let outcomes: Vec<_> = kept
            .into_iter()
            .map(|kept| self.execute_kept(kept))
            .collect();
        self.sequence_empty_commits(self.horizon_distance() - 2)
            .await;
        let before_horizon = self.sequence_kept(before_horizon).await;
        self.sequence_dropped_at_the_horizon(object_id, at_horizon)
            .await;
        let outcomes = outcomes
            .try_into()
            .unwrap_or_else(|_| unreachable!("the commit kept every transaction"));
        (outcomes, before_horizon)
    }

    /// Like [`Self::sequence_around_the_deletion_horizon`], but sequences
    /// commits `D` and `D + K - 1` before anything executes and hands the
    /// transactions of both to the execution scheduler together. Returns
    /// their effects, commit `D` first.
    pub async fn sequence_and_enqueue_around_the_deletion_horizon<
        const N: usize,
        const M: usize,
    >(
        &mut self,
        object_id: ObjectId,
        at_deletion: [TransactionEnvelope; N],
        before_horizon: [TransactionEnvelope; M],
        at_horizon: TransactionEnvelope,
    ) -> Vec<TransactionEffects> {
        let at_deletion = self.sequence_kept(at_deletion).await;
        self.sequence_empty_commits(self.horizon_distance() - 2)
            .await;
        let before_horizon = self.sequence_kept(before_horizon).await;
        let effects = self
            .enqueue_kept_and_execute_all(at_deletion.into_iter().chain(before_horizon))
            .await;
        self.sequence_dropped_at_the_horizon(object_id, at_horizon)
            .await;
        effects
    }

    /// Sequences `at_horizon` in the next commit and checks that the commit
    /// dropped it because `object_id` was deleted at its horizon.
    async fn sequence_dropped_at_the_horizon(
        &mut self,
        object_id: ObjectId,
        at_horizon: TransactionEnvelope,
    ) {
        let digest = *at_horizon.digest();
        assert!(
            self.sequence_user_transactions(&[at_horizon])
                .await
                .is_empty()
        );
        self.assert_dropped_at_the_commit(digest, object_id).await;
    }
}

#[tokio::test]
async fn test_delete_shared_object() {
    let mut user1 = TestRunner::new("shared_object_deletion").await;
    let effects = user1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (cert, cert_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (effects, error) = user1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(error.is_none());

    assert_eq!(effects.deleted().len(), 1);

    // assert the shared object was deleted
    let deleted_obj_id = effects.deleted()[0].object_id;
    let shared_obj_id = effects.input_shared_objects()[0]
        .object_reference()
        .object_id;
    assert_eq!(deleted_obj_id, shared_obj_id);

    // assert the version of the deleted shared object was incremented
    let deleted_obj_ver = effects.deleted()[0].version;
    assert_eq!(deleted_obj_ver, 4);

    // assert the rest of the effects are as expected
    assert!(effects.status().is_success());
    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    assert_eq!(
        user1
            .object_exists_in_marker_table(&deleted_obj_id, &deleted_obj_ver, 0)
            .unwrap(),
        *effects.transaction_digest(),
    );
}

#[tokio::test]
async fn test_delete_shared_object_immut() {
    let mut user1 = TestRunner::new("shared_object_deletion").await;
    let effects = user1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;

    let (cert, cert_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (effects, _) = user1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(effects.status().is_failure());

    assert!(matches!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::CommandArgumentError {
            argument: 0,
            kind: CommandArgumentError::InvalidObjectByValue
        }
    ));
}

#[tokio::test]
async fn test_delete_shared_object_immut_mut_mut_interleave() {
    let mut user1 = TestRunner::new("shared_object_deletion").await;
    let effects = user1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx_immut1 = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx_immut2 = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (cert_immut1, cert_immut1_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx_immut1)
        .await
        .unwrap();

    let (cert, cert_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (cert_immut2, cert_immut2_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx_immut2)
        .await
        .unwrap();

    // Try and delete the shared object with the object passed as non-mutable
    let (effects, _) = user1
        .execute_sequenced_certificate_to_effects(cert_immut1, cert_immut1_versions)
        .await
        .unwrap();

    assert!(effects.status().is_failure());

    assert!(matches!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::CommandArgumentError {
            argument: 0,
            kind: CommandArgumentError::InvalidObjectByValue
        }
    ));

    // Now do an actual deletion
    let (effects, error) = user1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(error.is_none());
    assert_eq!(effects.deleted().len(), 1);

    // assert the shared object was deleted
    let deleted_obj_id = effects.deleted()[0].object_id;
    let shared_obj_id = effects.input_shared_objects()[0]
        .object_reference()
        .object_id;
    assert_eq!(deleted_obj_id, shared_obj_id);

    // assert the version of the deleted shared object was incremented
    let deleted_obj_ver = effects.deleted()[0].version;
    assert_eq!(deleted_obj_ver, 4);

    // assert the rest of the effects are as expected
    assert!(effects.status().is_success());
    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    assert_eq!(
        user1
            .object_exists_in_marker_table(&deleted_obj_id, &deleted_obj_ver, 0)
            .unwrap(),
        *effects.transaction_digest(),
    );

    // Try to delete again with the object passed as mutable and make sure we get
    // `InputObjectDeleted`.
    let (effects, _) = user1
        .execute_sequenced_certificate_to_effects(cert_immut2, cert_immut2_versions)
        .await
        .unwrap();

    assert!(effects.status().is_failure());
    assert_eq!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::InputObjectDeleted
    );
}

/// The P-COOL counterpart of
/// `test_delete_shared_object_immut_mut_mut_interleave`: the read-only
/// deletion and the deletion are sequenced in one commit, a second deletion
/// before the horizon is kept and fails, and a third one at the horizon is
/// dropped.
#[tokio::test]
async fn test_delete_shared_object_immut_mut_mut_interleave_pcool_flow() {
    let mut user1 = TestRunner::new("shared_object_deletion").await;
    let effects = user1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx_immut = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx_2 = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx_3 = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user1.sequence_past_setup().await;

    let ([(effects, _), (delete_effects, error)], [delete_2]) = user1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx_immut, delete_obj_tx],
            [delete_obj_tx_2],
            delete_obj_tx_3,
        )
        .await;

    assert!(matches!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::CommandArgumentError {
            argument: 0,
            kind: CommandArgumentError::InvalidObjectByValue
        }
    ));
    assert!(error.is_none());
    assert_deleted_shared_object(&mut user1, &delete_effects, shared_obj_id);

    let (effects, _) = user1.execute_kept(delete_2);
    assert_failed_on_a_deleted_shared_object(&effects, delete_effects.transaction_digest());
}

#[tokio::test]
async fn test_delete_shared_object_immut_mut_immut_interleave() {
    let mut user1 = TestRunner::new("shared_object_deletion").await;
    let effects = user1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx_immut1 = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx_immut2 = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;

    let (cert_immut1, cert_immut1_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx_immut1)
        .await
        .unwrap();

    let (cert_immut2, cert_immut2_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx_immut2)
        .await
        .unwrap();

    let (effects, _) = user1
        .execute_sequenced_certificate_to_effects(cert_immut1, cert_immut1_versions)
        .await
        .unwrap();

    assert!(effects.status().is_failure());

    assert!(matches!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::CommandArgumentError {
            argument: 0,
            kind: CommandArgumentError::InvalidObjectByValue
        }
    ));

    // Now do an actual deletion

    let delete_obj_tx = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (cert, cert_versions) = user1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (effects, error) = user1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(error.is_none());

    assert_eq!(effects.deleted().len(), 1);

    // assert the shared object was deleted
    let deleted_obj_id = effects.deleted()[0].object_id;
    let shared_obj_id = effects.input_shared_objects()[0]
        .object_reference()
        .object_id;
    assert_eq!(deleted_obj_id, shared_obj_id);

    // assert the version of the deleted shared object was incremented
    let deleted_obj_ver = effects.deleted()[0].version;
    assert_eq!(deleted_obj_ver, 4);

    // assert the rest of the effects are as expected
    assert!(effects.status().is_success());
    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    assert_eq!(
        user1
            .object_exists_in_marker_table(&deleted_obj_id, &deleted_obj_ver, 0)
            .unwrap(),
        *effects.transaction_digest(),
    );

    let (effects, _) = user1
        .execute_sequenced_certificate_to_effects(cert_immut2, cert_immut2_versions)
        .await
        .unwrap();

    assert!(effects.status().is_failure());
}

/// The P-COOL counterpart of
/// `test_delete_shared_object_immut_mut_immut_interleave`: the two read-only
/// deletions are sequenced in one commit and the deletion in the next, so the
/// second read-only deletion executes after it and fails. A third one at the
/// horizon of the deletion is dropped.
#[tokio::test]
async fn test_delete_shared_object_immut_mut_immut_interleave_pcool_flow() {
    let mut user1 = TestRunner::new("shared_object_deletion").await;
    let effects = user1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx_immut1 = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx_immut2 = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx = user1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx_immut3 = user1
        .delete_shared_obj_tx_immut(shared_obj_id, initial_shared_version)
        .await;
    user1.sequence_past_setup().await;
    let [immut1, immut2] = user1
        .sequence_kept([delete_obj_tx_immut1, delete_obj_tx_immut2])
        .await;

    let (effects, _) = user1.execute_kept(immut1);
    assert!(matches!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::CommandArgumentError {
            argument: 0,
            kind: CommandArgumentError::InvalidObjectByValue
        }
    ));

    let ([(effects, error)], []) = user1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx],
            [],
            delete_obj_tx_immut3,
        )
        .await;
    assert!(error.is_none());
    assert_deleted_shared_object(&mut user1, &effects, shared_obj_id);

    let (effects, _) = user1.execute_kept(immut2);
    assert!(effects.status().is_failure());
}

#[tokio::test]
async fn test_mutate_after_delete() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (mutate_cert, mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(mutate_obj_tx)
        .await
        .unwrap();

    let (orig_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert, delete_cert_versions)
        .await
        .unwrap();

    let digest = orig_effects.transaction_digest();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(mutate_cert, mutate_cert_versions)
        .await
        .unwrap();

    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    assert!(effects.dependencies().contains(digest));
}

/// The P-COOL counterpart of `test_mutate_after_delete`. A mutation sequenced
/// while the deletion's commit is above the horizon is kept and fails with
/// `InputObjectDeleted`; one sequenced once that commit is at the horizon is
/// dropped at the commit.
#[tokio::test]
async fn test_mutate_after_delete_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let late_mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let ([(delete_effects, _)], [mutate]) = user_1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx],
            [mutate_obj_tx],
            late_mutate_obj_tx,
        )
        .await;
    assert_deleted_shared_object(&mut user_1, &delete_effects, shared_obj_id);

    let (effects, error) = user_1.execute_kept(mutate);
    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert_failed_on_a_deleted_shared_object(&effects, delete_effects.transaction_digest());
}

#[tokio::test]
async fn test_delete_after_delete() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let delete_obj_tx1 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx0 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert0, delete_cert0_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx0)
        .await
        .unwrap();

    let (delete_cert1, delete_cert1_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx1)
        .await
        .unwrap();

    let (orig_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert0, delete_cert0_versions)
        .await
        .unwrap();

    let digest = orig_effects.transaction_digest();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert1, delete_cert1_versions)
        .await
        .unwrap();

    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    assert!(effects.dependencies().contains(digest));
}

/// The P-COOL counterpart of `test_delete_after_delete`. A deletion sequenced
/// while the first deletion's commit is above the horizon is kept and fails
/// with `InputObjectDeleted`; one sequenced once that commit is at the
/// horizon is dropped at the commit.
#[tokio::test]
async fn test_delete_after_delete_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx0 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx1 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx2 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let ([(delete_effects, _)], [delete_1]) = user_1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx0],
            [delete_obj_tx1],
            delete_obj_tx2,
        )
        .await;
    assert_deleted_shared_object(&mut user_1, &delete_effects, shared_obj_id);

    let (effects, error) = user_1.execute_kept(delete_1);
    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert_failed_on_a_deleted_shared_object(&effects, delete_effects.transaction_digest());
}

#[tokio::test]
async fn test_shifting_mutate_and_deletes_multiple_objects() {
    let mut runner = TestRunner::new("shared_object_deletion").await;
    let effects1 = runner.create_shared_object().await;
    let effects2 = runner.create_shared_object().await;
    let (so1, so1_isv) = {
        let shared_obj = *effects1.created()[0].reference();
        (shared_obj.object_id, shared_obj.version)
    };
    let (so2, so2_isv) = {
        let shared_obj = *effects2.created()[0].reference();
        (shared_obj.object_id, shared_obj.version)
    };

    // Test that in the presence of multiple shared objects one of which may be
    // deleted, that we track versions, notifications, transaction dependencies,
    // and execute correctly.

    // Tx_i^j = Transaction i on shared object So_j
    // R = Read, M = Write/Mutate, _ = not present
    //      So_1, So_2
    // 0 => C   , C  -> Success, Success
    // 1 => D   , _  -> Success, Tx_0^1, _
    // 2 => R   , M  -> Fail   , Tx_1^1, Tx_0^2
    // 3 => M   , R  -> Fail   , Tx_1^1, Tx_2^2
    // 4 => R   , R  -> Fail   , Tx_3^1, Tx_2^2
    // 5 => _   , R  -> Success, _     , Tx_2^2
    // 6 => _   , M  -> Success, _     , Tx_2^2
    // 7 => M   , M  -> Fail   , Tx_3^1, Tx_6^2
    // 8 => _   , M  -> Success, _     , Tx_7^2

    // Tx_1
    let tx_1 = runner.delete_shared_obj_tx(so1, so1_isv).await;

    // Tx_2
    let tx_2 = runner
        .mutate_and_read((so1, so1_isv, false), (so2, so2_isv, true))
        .await;

    // Tx_3
    let tx_3 = runner
        .mutate_and_read((so1, so1_isv, true), (so2, so2_isv, false))
        .await;

    // Tx_4
    let tx_4 = runner
        .mutate_and_read((so1, so1_isv, false), (so2, so2_isv, false))
        .await;

    // Tx_5
    let tx_5 = runner.read_shared_obj_tx(so2, so2_isv).await;

    // Tx_6
    let tx_6 = runner.mutate_shared_obj_tx(so2, so2_isv).await;

    // Tx_7
    let tx_7 = runner
        .mutate_and_read((so1, so1_isv, true), (so2, so2_isv, true))
        .await;

    // Tx_8
    let tx_8 = runner.mutate_shared_obj_tx(so2, so2_isv).await;

    let txs = [tx_1, tx_2, tx_3, tx_4, tx_5, tx_6, tx_7, tx_8];
    let mut certs = vec![];
    for tx in txs.iter() {
        let (cert, assigned_versions) = runner
            .certify_shared_obj_transaction(tx.clone())
            .await
            .unwrap();
        certs.push((
            cert,
            ExecutionEnv::new().with_assigned_versions(assigned_versions),
        ));
    }

    let effects = runner.enqueue_all_and_execute_all(certs).await.unwrap();

    assert_shifting_mutate_and_deletes_effects(&txs, &effects);
}

/// The P-COOL counterpart of
/// `test_shifting_mutate_and_deletes_multiple_objects`: the deletion is
/// sequenced above the horizon of the other transactions' commit, so they are
/// kept and scheduled. A transaction on the deleted object at the horizon is
/// dropped.
#[tokio::test]
async fn test_shifting_mutate_and_deletes_multiple_objects_pcool_flow() {
    let mut runner = TestRunner::new_without_congestion_control("shared_object_deletion").await;
    let effects1 = runner.create_shared_object().await;
    let effects2 = runner.create_shared_object().await;
    let (so1, so1_isv) = {
        let shared_obj = *effects1.created()[0].reference();
        (shared_obj.object_id, shared_obj.version)
    };
    let (so2, so2_isv) = {
        let shared_obj = *effects2.created()[0].reference();
        (shared_obj.object_id, shared_obj.version)
    };
    let txs = [
        runner.delete_shared_obj_tx(so1, so1_isv).await,
        runner
            .mutate_and_read((so1, so1_isv, false), (so2, so2_isv, true))
            .await,
        runner
            .mutate_and_read((so1, so1_isv, true), (so2, so2_isv, false))
            .await,
        runner
            .mutate_and_read((so1, so1_isv, false), (so2, so2_isv, false))
            .await,
        runner.read_shared_obj_tx(so2, so2_isv).await,
        runner.mutate_shared_obj_tx(so2, so2_isv).await,
        runner
            .mutate_and_read((so1, so1_isv, true), (so2, so2_isv, true))
            .await,
        runner.mutate_shared_obj_tx(so2, so2_isv).await,
    ];
    let late_tx = runner
        .mutate_and_read((so1, so1_isv, true), (so2, so2_isv, true))
        .await;
    runner.sequence_past_setup().await;

    let [delete_tx, tx_2, tx_3, tx_4, tx_5, tx_6, tx_7, tx_8] = txs.clone();
    let effects = runner
        .sequence_and_enqueue_around_the_deletion_horizon(
            so1,
            [delete_tx],
            [tx_2, tx_3, tx_4, tx_5, tx_6, tx_7, tx_8],
            late_tx,
        )
        .await;

    assert_shifting_mutate_and_deletes_effects(&txs, &effects);
}

#[tokio::test]
async fn test_mutate_after_delete_enqueued() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let mutate_obj_tx_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (mutate_cert, mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(mutate_obj_tx)
        .await
        .unwrap();

    let (mutate_cert_2, mutate_cert_2_versions) = user_1
        .certify_shared_obj_transaction(mutate_obj_tx_2)
        .await
        .unwrap();

    let txs = [
        (delete_cert, delete_cert_versions),
        (mutate_cert, mutate_cert_versions),
        (mutate_cert_2, mutate_cert_2_versions),
    ]
    .into_iter()
    .map(|(cert, assigned_versions)| {
        (
            cert,
            ExecutionEnv::new().with_assigned_versions(assigned_versions),
        )
    })
    .collect();

    let res = user_1.enqueue_all_and_execute_all(txs).await.unwrap();

    let effects = res.get(1).unwrap();

    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    let digest = effects.transaction_digest();

    let effects = res.get(2).unwrap();
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    assert!(effects.dependencies().contains(digest));
}

/// The P-COOL counterpart of `test_mutate_after_delete_enqueued`: the two
/// mutations are kept before the horizon of the deletion and scheduled, a
/// third one at the horizon is dropped.
#[tokio::test]
async fn test_mutate_after_delete_enqueued_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx_3 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let res = user_1
        .sequence_and_enqueue_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx],
            [mutate_obj_tx, mutate_obj_tx_2],
            mutate_obj_tx_3,
        )
        .await;

    assert!(res[0].status().is_success());
    assert_failed_on_a_deleted_shared_object(&res[1], res[0].transaction_digest());
    assert_failed_on_a_deleted_shared_object(&res[2], res[1].transaction_digest());
}

#[tokio::test]
async fn test_delete_after_delete_enqueued() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let delete_obj_tx0 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx1 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx_2 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx0)
        .await
        .unwrap();

    let (delete_cert1, delete_cert1_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx1)
        .await
        .unwrap();

    let (delete_cert_2, delete_cert_2_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx_2)
        .await
        .unwrap();

    let txs = [
        (delete_cert, delete_cert_versions),
        (delete_cert1, delete_cert1_versions),
        (delete_cert_2, delete_cert_2_versions),
    ]
    .into_iter()
    .map(|(cert, assigned_versions)| {
        (
            cert,
            ExecutionEnv::new().with_assigned_versions(assigned_versions),
        )
    })
    .collect();

    let res = user_1.enqueue_all_and_execute_all(txs).await.unwrap();

    let effects = res.get(1).unwrap();

    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    let digest = effects.transaction_digest();

    let effects = res.get(2).unwrap();
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    assert!(effects.dependencies().contains(digest));
}

/// The P-COOL counterpart of `test_delete_after_delete_enqueued`: two later
/// deletions are kept before the horizon of the first one and scheduled, a
/// fourth one at the horizon is dropped.
#[tokio::test]
async fn test_delete_after_delete_enqueued_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx0 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx1 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx2 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx3 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let res = user_1
        .sequence_and_enqueue_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx0],
            [delete_obj_tx1, delete_obj_tx2],
            delete_obj_tx3,
        )
        .await;

    assert!(res[0].status().is_success());
    assert_failed_on_a_deleted_shared_object(&res[1], res[0].transaction_digest());
    assert_failed_on_a_deleted_shared_object(&res[2], res[1].transaction_digest());
}

#[tokio::test]
async fn test_mutate_interleaved_read_only_enqueued_after_delete() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let mutate_obj_tx_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let read_obj_tx_1 = user_1
        .read_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let read_obj_tx_2 = user_1
        .read_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (read_cert_1, read_cert_1_versions) = user_1
        .certify_shared_obj_transaction(read_obj_tx_1)
        .await
        .unwrap();

    let (mutate_cert, mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(mutate_obj_tx)
        .await
        .unwrap();

    let (read_cert_2, read_cert_2_versions) = user_1
        .certify_shared_obj_transaction(read_obj_tx_2)
        .await
        .unwrap();

    let (mutate_cert_2, mutate_cert_2_versions) = user_1
        .certify_shared_obj_transaction(mutate_obj_tx_2)
        .await
        .unwrap();

    let txs = [
        (delete_cert, delete_cert_versions),
        (read_cert_1, read_cert_1_versions),
        (mutate_cert, mutate_cert_versions),
        (read_cert_2, read_cert_2_versions),
        (mutate_cert_2, mutate_cert_2_versions),
    ]
    .into_iter()
    .map(|(cert, assigned_versions)| {
        (
            cert,
            ExecutionEnv::new().with_assigned_versions(assigned_versions),
        )
    })
    .collect();

    let res = user_1.enqueue_all_and_execute_all(txs).await.unwrap();

    let delete_digest = res.first().unwrap().transaction_digest();
    let first_mutate_digest = res.get(2).unwrap().transaction_digest();

    {
        let effects = res.get(1).unwrap();

        assert!(effects.status().is_failure());
        assert_eq!(effects.deleted().len(), 0);

        assert!(effects.created().is_empty());
        assert!(effects.unwrapped_then_deleted().is_empty());
        assert!(effects.wrapped().is_empty());

        // The gas coin gets mutated
        assert_eq!(effects.mutated().len(), 1);
    }

    {
        let effects = res.get(2).unwrap();
        assert!(effects.status().is_failure());
        assert_eq!(effects.deleted().len(), 0);

        assert!(effects.created().is_empty());
        assert!(effects.unwrapped_then_deleted().is_empty());
        assert!(effects.wrapped().is_empty());

        // The gas coin gets mutated
        assert_eq!(effects.mutated().len(), 1);

        assert!(effects.dependencies().contains(delete_digest));
    }

    {
        let effects = res.get(3).unwrap();
        assert!(effects.status().is_failure());
        assert_eq!(effects.deleted().len(), 0);

        assert!(effects.created().is_empty());
        assert!(effects.unwrapped_then_deleted().is_empty());
        assert!(effects.wrapped().is_empty());

        // The gas coin gets mutated
        assert_eq!(effects.mutated().len(), 1);

        // NB: the tx dependency is now on the mutating tx
        assert!(effects.dependencies().contains(first_mutate_digest));
    }

    {
        let effects = res.get(4).unwrap();
        assert!(effects.status().is_failure());
        assert_eq!(effects.deleted().len(), 0);

        assert!(effects.created().is_empty());
        assert!(effects.unwrapped_then_deleted().is_empty());
        assert!(effects.wrapped().is_empty());

        // The gas coin gets mutated
        assert_eq!(effects.mutated().len(), 1);

        // NB: the tx dependency is still on the first mutation tx and not on the
        // intervening read of the SO.
        assert!(effects.dependencies().contains(first_mutate_digest));
    }
}

/// The P-COOL counterpart of
/// `test_mutate_interleaved_read_only_enqueued_after_delete`: the reads and
/// mutations are kept before the horizon of the deletion and scheduled, a
/// read at the horizon is dropped.
#[tokio::test]
async fn test_mutate_interleaved_read_only_enqueued_after_delete_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let read_obj_tx_1 = user_1
        .read_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let read_obj_tx_2 = user_1
        .read_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let read_obj_tx_3 = user_1
        .read_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let res = user_1
        .sequence_and_enqueue_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx],
            [read_obj_tx_1, mutate_obj_tx, read_obj_tx_2, mutate_obj_tx_2],
            read_obj_tx_3,
        )
        .await;

    assert!(res[0].status().is_success());
    let delete_digest = res[0].transaction_digest();
    let first_mutate_digest = res[2].transaction_digest();
    assert_failed_on_a_deleted_shared_object(&res[1], delete_digest);
    assert_failed_on_a_deleted_shared_object(&res[2], delete_digest);
    // The read after the first mutation depends on that mutation, and so does
    // the second mutation, not on the read between them.
    assert_failed_on_a_deleted_shared_object(&res[3], first_mutate_digest);
    assert_failed_on_a_deleted_shared_object(&res[4], first_mutate_digest);
}

#[tokio::test]
async fn test_delete_with_shared_after_mutate_enqueued() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects_0 = user_1.create_shared_object().await;

    let shared_obj = *effects_0.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    user_1
        .mutate_n_times(3, shared_obj_id, initial_shared_version)
        .await;

    let effects_2 = user_1.create_shared_object().await;

    let shared_obj_2 = *effects_2.created()[0].reference();
    let shared_obj_id_2 = shared_obj_2.object_id;
    let initial_shared_version_2 = shared_obj_2.version;

    // delete object with the higher version
    let delete_tx = user_1
        .delete_shared_obj_with_shared_tx(
            shared_obj_id_2,
            initial_shared_version_2,
            shared_obj_id,
            initial_shared_version,
        )
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_tx)
        .await
        .unwrap();

    let mutate_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id_2, initial_shared_version_2)
        .await;

    let (mutate_cert, mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(mutate_tx)
        .await
        .unwrap();

    let second_object_effects = user_1.create_shared_object().await;
    let second_shared_obj = *second_object_effects.created()[0].reference();
    let second_shared_obj_id = second_shared_obj.object_id;
    let second_initial_shared_version = second_shared_obj.version;

    user_1
        .mutate_n_times(10, second_shared_obj_id, second_initial_shared_version)
        .await;

    let second_obj_version = user_1.get_object_latest_version(second_shared_obj_id);
    assert_eq!(second_obj_version, 15);

    let second_mutate_tx = user_1
        .mutate_shared_obj_with_shared_tx(
            second_shared_obj_id,
            second_initial_shared_version,
            shared_obj_id,
            initial_shared_version,
        )
        .await;

    let (second_mutate_cert, second_mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(second_mutate_tx)
        .await
        .unwrap();

    let third_mutate_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (third_mutate_cert, third_mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(third_mutate_tx)
        .await
        .unwrap();

    // create an execution order where the second mutation on an already deleted
    // shared object expects a higher version because of higher versioned
    // additional input expected input seq numbers (4, 6) (7) (15, 7_deleted)
    // (16_deleted)
    let txs = [
        (delete_cert, delete_cert_versions),
        (mutate_cert, mutate_cert_versions),
        (second_mutate_cert, second_mutate_cert_versions),
        (third_mutate_cert, third_mutate_cert_versions),
    ]
    .into_iter()
    .map(|(cert, assigned_versions)| {
        (
            cert,
            ExecutionEnv::new().with_assigned_versions(assigned_versions),
        )
    })
    .collect();

    let res = user_1.enqueue_all_and_execute_all(txs).await.unwrap();

    let delete_effects = res.first().unwrap();
    assert!(delete_effects.status().is_success());
    let deleted_obj_ver = delete_effects.deleted()[0].version;

    assert!(
        user_1
            .object_exists_in_marker_table(&shared_obj_id, &deleted_obj_ver, 0)
            .is_some()
    );

    let mutate_effects = res.get(1).unwrap();
    assert!(mutate_effects.status().is_success());

    let second_mutate_effects = res.get(2).unwrap();
    assert!(second_mutate_effects.status().is_failure());

    let third_mutate_effects = res.get(3).unwrap();
    assert!(third_mutate_effects.status().is_failure());
}

/// The P-COOL counterpart of `test_delete_with_shared_after_mutate_enqueued`:
/// the three mutations are kept before the horizon of the deletion and
/// scheduled, a mutation of the deleted object at the horizon is dropped.
#[tokio::test]
async fn test_delete_with_shared_after_mutate_enqueued_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects_0 = user_1.create_shared_object().await;
    let shared_obj = *effects_0.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    user_1
        .mutate_n_times(3, shared_obj_id, initial_shared_version)
        .await;

    let effects_2 = user_1.create_shared_object().await;
    let shared_obj_2 = *effects_2.created()[0].reference();
    let shared_obj_id_2 = shared_obj_2.object_id;
    let initial_shared_version_2 = shared_obj_2.version;

    let second_object_effects = user_1.create_shared_object().await;
    let second_shared_obj = *second_object_effects.created()[0].reference();
    let second_shared_obj_id = second_shared_obj.object_id;
    let second_initial_shared_version = second_shared_obj.version;
    user_1
        .mutate_n_times(10, second_shared_obj_id, second_initial_shared_version)
        .await;
    assert_eq!(user_1.get_object_latest_version(second_shared_obj_id), 15);

    // Deletes the object with the higher version.
    let delete_tx = user_1
        .delete_shared_obj_with_shared_tx(
            shared_obj_id_2,
            initial_shared_version_2,
            shared_obj_id,
            initial_shared_version,
        )
        .await;
    let mutate_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id_2, initial_shared_version_2)
        .await;
    let second_mutate_tx = user_1
        .mutate_shared_obj_with_shared_tx(
            second_shared_obj_id,
            second_initial_shared_version,
            shared_obj_id,
            initial_shared_version,
        )
        .await;
    let third_mutate_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let late_mutate_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let res = user_1
        .sequence_and_enqueue_around_the_deletion_horizon(
            shared_obj_id,
            [delete_tx],
            [mutate_tx, second_mutate_tx, third_mutate_tx],
            late_mutate_tx,
        )
        .await;

    assert!(res[0].status().is_success());
    let deleted_obj_ver = res[0].deleted()[0].version;
    assert!(
        user_1
            .object_exists_in_marker_table(&shared_obj_id, &deleted_obj_ver, 0)
            .is_some()
    );
    assert!(res[1].status().is_success());
    for effects in &res[2..] {
        assert_eq!(
            effects.status().clone().unwrap_err().0,
            ExecutionFailureStatus::InputObjectDeleted
        );
    }
}

#[tokio::test]
async fn test_wrap_not_allowed() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let wrap_shared_obj_tx = user_1
        .wrap_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (wrap_cert, wrap_cert_versions) = user_1
        .certify_shared_obj_transaction(wrap_shared_obj_tx)
        .await
        .unwrap();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(wrap_cert, wrap_cert_versions)
        .await
        .unwrap();

    assert!(matches!(
        error.unwrap().kind(),
        SharedObjectOperationNotAllowed
    ));

    let new_version = user_1.get_object_latest_version(shared_obj_id);
    assert_eq!(new_version, 4);
    assert_eq!(effects.mutated().len(), 2);
}

#[tokio::test]
async fn test_vec_delete() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let shared_obj_tx = user_1
        .vec_delete_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (cert, cert_versions) = user_1
        .certify_shared_obj_transaction(shared_obj_tx)
        .await
        .unwrap();

    let (_effects, error) = user_1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(error.is_none());
}

#[tokio::test]
async fn test_convert_to_owned_not_allowed() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let tx = user_1
        .transfer_to_single_owner_tx(shared_obj_id, initial_shared_version)
        .await;

    let (cert, cert_versions) = user_1.certify_shared_obj_transaction(tx).await.unwrap();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(matches!(
        error.unwrap().kind(),
        SharedObjectOperationNotAllowed
    ));

    let new_version = user_1.get_object_latest_version(shared_obj_id);
    assert_eq!(new_version, 4);
    assert_eq!(effects.mutated().len(), 2);
}

#[tokio::test]
async fn test_freeze_not_allowed() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let tx = user_1
        .freeze_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (cert, cert_versions) = user_1.certify_shared_obj_transaction(tx).await.unwrap();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(cert, cert_versions)
        .await
        .unwrap();

    assert!(matches!(
        error.unwrap().kind(),
        SharedObjectOperationNotAllowed
    ));

    let new_version = user_1.get_object_latest_version(shared_obj_id);
    assert_eq!(new_version, 4);
    assert_eq!(effects.mutated().len(), 2);
}

#[tokio::test]
async fn test_deletion_twice() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx_2 = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (delete_cert_2, delete_cert_2_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx_2)
        .await
        .unwrap();

    let (_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert, delete_cert_versions)
        .await
        .unwrap();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert_2, delete_cert_2_versions)
        .await
        .unwrap();

    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));

    let new_version = user_1.get_object_latest_version(shared_obj_id);
    assert_eq!(new_version, 4);
    assert_eq!(effects.mutated().len(), 1);
}

#[tokio::test]
async fn test_certs_fail_after_delete() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert, delete_cert_versions)
        .await
        .unwrap();

    let mutate_obj_tx = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let mutate_cert_result = user_1.certify_shared_obj_transaction(mutate_obj_tx).await;

    // In same epoch, so can still certify this transaction even though it uses a
    // deleted shared object.
    assert!(mutate_cert_result.is_ok());
}

#[tokio::test]
async fn test_delete_before_two_mutations() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    // t1 mutates object
    // t2 mutates object
    // t3 deletes object

    // execution order t3 -> t1 -> t2
    let tx_mutate_1 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let tx_mutate_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (mutate_cert_1, mutate_cert_1_versions) = user_1
        .certify_shared_obj_transaction(tx_mutate_1)
        .await
        .unwrap();

    let (mutate_cert_2, mutate_cert_2_versions) = user_1
        .certify_shared_obj_transaction(tx_mutate_2)
        .await
        .unwrap();

    let (delete_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert, delete_cert_versions)
        .await
        .unwrap();

    let delete_digest = delete_effects.transaction_digest();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(mutate_cert_1, mutate_cert_1_versions)
        .await
        .unwrap();

    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    assert!(effects.dependencies().contains(delete_digest));
    let mutate_digest = effects.transaction_digest();

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(mutate_cert_2, mutate_cert_2_versions)
        .await
        .unwrap();

    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);

    assert!(effects.dependencies().contains(mutate_digest));
}

/// The P-COOL counterpart of `test_delete_before_two_mutations`: both
/// mutations are kept before the horizon of the deletion and fail, a third
/// one at the horizon is dropped.
#[tokio::test]
async fn test_delete_before_two_mutations_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let tx_mutate_1 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let tx_mutate_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let tx_mutate_3 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let ([(delete_effects, _)], [mutate_1, mutate_2]) = user_1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx],
            [tx_mutate_1, tx_mutate_2],
            tx_mutate_3,
        )
        .await;
    assert!(delete_effects.status().is_success());

    let (effects, error) = user_1.execute_kept(mutate_1);
    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert_failed_on_a_deleted_shared_object(&effects, delete_effects.transaction_digest());

    let (effects_2, error) = user_1.execute_kept(mutate_2);
    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert_failed_on_a_deleted_shared_object(&effects_2, effects.transaction_digest());
}

#[tokio::test]
async fn test_object_lock_conflict() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let owned_effects = user_1.create_owned_object().await;

    assert_eq!(owned_effects.created().len(), 1);
    let owned_obj = *owned_effects.created()[0].reference();

    let delete_obj_tx = user_1
        .delete_shared_obj_with_owned_tx(owned_obj, shared_obj_id, initial_shared_version)
        .await;

    let _delete_cert = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let mutate_obj_tx = user_1
        .mutate_shared_obj_with_owned_tx(owned_obj, shared_obj_id, initial_shared_version)
        .await;

    let mutate_cert_res = user_1.certify_shared_obj_transaction(mutate_obj_tx).await;

    assert!(matches!(
        mutate_cert_res.err(),
        Some(IotaError::ObjectLockConflict { .. })
    ));
}

#[tokio::test]
async fn test_owned_object_version_increments_on_cert_denied() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    let owned_effects = user_1.create_owned_object().await;

    assert_eq!(owned_effects.created().len(), 1);
    let owned_obj = *owned_effects.created()[0].reference();
    let owned_obj_id = owned_obj.object_id;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let mutate_obj_tx = user_1
        .mutate_shared_obj_with_owned_tx(owned_obj, shared_obj_id, initial_shared_version)
        .await;

    let (mutate_cert, mutate_cert_versions) = user_1
        .certify_shared_obj_transaction(mutate_obj_tx)
        .await
        .unwrap();

    user_1
        .execute_sequenced_certificate_to_effects(delete_cert, delete_cert_versions)
        .await
        .unwrap();

    let version = user_1.get_object_latest_version(owned_obj_id);
    assert_eq!(version, 4);

    user_1
        .execute_sequenced_certificate_to_effects(mutate_cert, mutate_cert_versions)
        .await
        .unwrap();

    let next_version = user_1.get_object_latest_version(owned_obj_id);
    assert_eq!(next_version, 5);
}

/// The P-COOL counterpart of
/// `test_owned_object_version_increments_on_cert_denied`: a mutation kept
/// before the horizon of the deletion fails and bumps the version of its owned
/// input, one dropped at the horizon leaves its owned input alone.
#[tokio::test]
async fn test_owned_object_version_increments_on_deleted_shared_input_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let owned_effects = user_1.create_owned_object().await;
    let owned_obj = *owned_effects.created()[0].reference();
    let owned_obj_id = owned_obj.object_id;
    let late_owned_effects = user_1.create_owned_object().await;
    let late_owned_obj = *late_owned_effects.created()[0].reference();
    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let mutate_obj_tx = user_1
        .mutate_shared_obj_with_owned_tx(owned_obj, shared_obj_id, initial_shared_version)
        .await;
    let late_mutate_obj_tx = user_1
        .mutate_shared_obj_with_owned_tx(late_owned_obj, shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let ([(delete_effects, _)], [mutate]) = user_1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [delete_obj_tx],
            [mutate_obj_tx],
            late_mutate_obj_tx,
        )
        .await;
    assert!(delete_effects.status().is_success());
    assert_eq!(user_1.get_object_latest_version(owned_obj_id), 4);
    assert_eq!(
        user_1.get_object_latest_version(late_owned_obj.object_id),
        late_owned_obj.version
    );

    let (effects, _) = user_1.execute_kept(mutate);
    assert_eq!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::InputObjectDeleted
    );
    assert!(
        effects
            .dependencies()
            .contains(delete_effects.transaction_digest())
    );
    assert_eq!(user_1.get_object_latest_version(owned_obj_id), 5);
}

#[tokio::test]
async fn test_interspersed_mutations_with_delete() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;

    assert_eq!(effects.created().len(), 1);

    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;

    // t1 mutates object
    // t2 mutates object
    // t3 deletes object

    // execution order t1 -> t3 -> t2
    let tx_mutate_1 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let tx_mutate_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;

    let (mutate_cert_1, mutate_cert_1_versions) = user_1
        .certify_shared_obj_transaction(tx_mutate_1)
        .await
        .unwrap();

    let (delete_cert, delete_cert_versions) = user_1
        .certify_shared_obj_transaction(delete_obj_tx)
        .await
        .unwrap();

    let (mutate_cert_2, mutate_cert_2_versions) = user_1
        .certify_shared_obj_transaction(tx_mutate_2)
        .await
        .unwrap();

    let (_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(mutate_cert_1, mutate_cert_1_versions)
        .await
        .unwrap();

    let (_effects, _error) = user_1
        .execute_sequenced_certificate_to_effects(delete_cert, delete_cert_versions)
        .await
        .unwrap();

    let (effects, error) = user_1
        .execute_sequenced_certificate_to_effects(mutate_cert_2, mutate_cert_2_versions)
        .await
        .unwrap();

    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert!(effects.status().is_failure());
    assert_eq!(effects.deleted().len(), 0);

    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());

    // The gas coin gets mutated
    assert_eq!(effects.mutated().len(), 1);
}

/// The P-COOL counterpart of `test_interspersed_mutations_with_delete`: a
/// mutation and the deletion are sequenced in one commit, a second mutation
/// before the horizon is kept and fails, and a third one at the horizon is
/// dropped.
#[tokio::test]
async fn test_interspersed_mutations_with_delete_pcool_flow() {
    let mut user_1 = TestRunner::new("shared_object_deletion").await;
    let effects = user_1.create_shared_object().await;
    let shared_obj = *effects.created()[0].reference();
    let shared_obj_id = shared_obj.object_id;
    let initial_shared_version = shared_obj.version;
    let tx_mutate_1 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let delete_obj_tx = user_1
        .delete_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let tx_mutate_2 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    let tx_mutate_3 = user_1
        .mutate_shared_obj_tx(shared_obj_id, initial_shared_version)
        .await;
    user_1.sequence_past_setup().await;

    let ([(effects, _), (delete_effects, _)], [mutate_2]) = user_1
        .sequence_around_the_deletion_horizon(
            shared_obj_id,
            [tx_mutate_1, delete_obj_tx],
            [tx_mutate_2],
            tx_mutate_3,
        )
        .await;
    assert!(effects.status().is_success());
    assert!(delete_effects.status().is_success());

    let (effects, error) = user_1.execute_kept(mutate_2);
    assert!(matches!(error.unwrap().kind(), InputObjectDeleted));
    assert_failed_on_a_deleted_shared_object(&effects, delete_effects.transaction_digest());
}

/// Checks that `effects` deleted the shared object `object_id`, which
/// `TestRunner::create_shared_object` created, and wrote its deletion marker.
fn assert_deleted_shared_object(
    runner: &mut TestRunner,
    effects: &TransactionEffects,
    object_id: ObjectId,
) {
    assert!(effects.status().is_success(), "{:?}", effects.status());
    assert_eq!(effects.deleted().len(), 1);
    assert_eq!(effects.deleted()[0].object_id, object_id);
    let deleted_version = effects.deleted()[0].version;
    assert_eq!(deleted_version, 4);
    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());
    assert_eq!(
        runner.object_exists_in_marker_table(&object_id, &deleted_version, 0),
        Some(*effects.transaction_digest())
    );
}

/// Checks that `effects` failed because a shared input was deleted, changed
/// only the gas coin, and depend on `previous`.
fn assert_failed_on_a_deleted_shared_object(
    effects: &TransactionEffects,
    previous: &TransactionDigest,
) {
    assert_eq!(
        effects.status().clone().unwrap_err().0,
        ExecutionFailureStatus::InputObjectDeleted,
        "{:?}",
        effects.status()
    );
    assert!(effects.deleted().is_empty());
    assert!(effects.created().is_empty());
    assert!(effects.unwrapped_then_deleted().is_empty());
    assert!(effects.wrapped().is_empty());
    assert_eq!(effects.mutated().len(), 1, "only the gas coin may change");
    assert!(effects.dependencies().contains(previous));
}

/// Checks the effects of the transactions of
/// `test_shifting_mutate_and_deletes_multiple_objects`, in the same order.
fn assert_shifting_mutate_and_deletes_effects(
    txs: &[TransactionEnvelope],
    effects: &[TransactionEffects],
) {
    // NB: effects and txs are zero indexed and txs are 1-indexed.

    // Tx_1
    {
        let effects = &effects[0];
        assert!(effects.status().is_success());
    }

    // Tx_2
    {
        let effects = &effects[1];
        assert!(effects.status().is_failure());
        assert_eq!(
            effects.status().clone().unwrap_err().0,
            ExecutionFailureStatus::InputObjectDeleted
        );
        assert!(effects.dependencies().contains(txs[0].digest()));
    }

    // Tx_3
    {
        let effects = &effects[2];
        assert!(effects.status().is_failure());
        assert_eq!(
            effects.status().clone().unwrap_err().0,
            ExecutionFailureStatus::InputObjectDeleted
        );
        assert!(effects.dependencies().contains(txs[0].digest()));
        assert!(effects.dependencies().contains(txs[1].digest()));
    }

    // Tx_4
    {
        let effects = &effects[3];
        assert!(effects.status().is_failure());
        assert_eq!(
            effects.status().clone().unwrap_err().0,
            ExecutionFailureStatus::InputObjectDeleted
        );
        assert!(effects.dependencies().contains(txs[2].digest()));
        assert!(effects.dependencies().contains(txs[1].digest()));
        assert!(!effects.dependencies().contains(txs[0].digest()));
    }

    // Tx_5
    {
        let effects = &effects[4];
        assert!(effects.status().is_success());
        assert!(effects.dependencies().contains(txs[1].digest()));
        assert!(!effects.dependencies().contains(txs[2].digest()));
        assert!(!effects.dependencies().contains(txs[0].digest()));
    }

    // Tx_6
    {
        let effects = &effects[5];
        assert!(effects.status().is_success());
        assert!(effects.dependencies().contains(txs[1].digest()));
        assert!(!effects.dependencies().contains(txs[2].digest()));
        assert!(!effects.dependencies().contains(txs[0].digest()));
    }

    // Tx_7
    {
        let effects = &effects[6];
        assert!(effects.status().is_failure());
        assert_eq!(
            effects.status().clone().unwrap_err().0,
            ExecutionFailureStatus::InputObjectDeleted
        );
        assert!(effects.dependencies().contains(txs[2].digest()));
        assert!(effects.dependencies().contains(txs[5].digest()));
    }

    // Tx_8
    {
        let effects = &effects[7];
        assert!(effects.status().is_success());
        assert!(effects.dependencies().contains(txs[6].digest()));
    }
}
