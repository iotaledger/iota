// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use fastcrypto::{hash::MultisetHash, traits::KeyPair};
use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, CheckpointSummary, EndOfEpochData, GasCostSummary, Identifier, ObjectId,
    ObjectReference, Transaction, TransactionDigest,
    crypto::{Intent, IntentScope},
};
use iota_types::{
    base_types::{AuthorityName, ExecutionDigests, random_object_ref},
    committee::{Committee, EpochId},
    crypto::{
        AccountPrivateKey, AuthorityKeyPair, AuthorityPublicKeyBytes, AuthoritySignInfo,
        AuthoritySignature, AuthorityStrongQuorumSignInfo, Signer,
    },
    effects::{SignedTransactionEffects, TestEffectsBuilder},
    error::IotaError,
    message_envelope::Envelope,
    messages_checkpoint::{CertifiedCheckpointSummary, VerifiedCheckpoint},
    messages_consensus::ConsensusTransactionKind,
    signature::VerifyParams,
    transaction::{
        CallArg, CertifiedTransaction, SenderSignedTransactionAPI, SignedTransaction,
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionAPI, TransactionEnvelope,
    },
    utils::{create_fake_transaction, to_sender_signed_transaction},
};
use move_core_types::account_address::AccountAddress;
use tokio::time::timeout;
use tracing::{info, warn};

use crate::{
    authority::{AuthorityState, ExecutionEnv},
    global_state_hasher::GlobalStateHasher,
};

const WAIT_FOR_TX_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn send_and_confirm_transaction(
    authority: &AuthorityState,
    fullnode: Option<&AuthorityState>,
    transaction: TransactionEnvelope,
) -> Result<(CertifiedTransaction, SignedTransactionEffects), IotaError> {
    // Make the initial request
    let epoch_store = authority.load_epoch_store_one_call_per_task();
    transaction.validity_check(&epoch_store.tx_validity_check_context())?;
    let transaction = epoch_store.verify_transaction(transaction)?;
    let response = authority
        .handle_transaction(&epoch_store, transaction.clone())
        .await?;
    let vote = response.status.into_signed_for_testing();

    // Collect signatures from a quorum of authorities
    let committee = authority.clone_committee_for_testing();
    let certificate = CertifiedTransaction::new(transaction.into_message(), vec![vote], &committee)
        .unwrap()
        .try_into_verified_for_testing(
            &committee,
            &VerifyParams::from_protocol_config(epoch_store.protocol_config()),
        )
        .unwrap();

    // Submit the confirmation. *Now* execution actually happens, and it should fail
    // when we try to look up our dummy module. we unfortunately don't get a
    // very descriptive error message, but we can at least see that something went
    // wrong inside the VM
    //
    // We also check the incremental effects of the transaction on the live object
    // set against GlobalStateHasher for testing and regression detection
    let state_acc =
        GlobalStateHasher::new_for_tests(authority.get_global_state_hash_store().clone());
    let mut state = state_acc.accumulate_cached_live_object_set_for_testing()?;
    let (result, _execution_error_opt) =
        authority.try_execute_for_test(&certificate, ExecutionEnv::new())?;
    let state_after = state_acc.accumulate_cached_live_object_set_for_testing()?;
    let effects_acc = state_acc.accumulate_effects(&[result.inner().data().clone()]);
    state.union(&effects_acc);

    assert_eq!(state_after.digest(), state.digest());

    if let Some(fullnode) = fullnode {
        fullnode.try_execute_for_test(&certificate, ExecutionEnv::new())?;
    }
    Ok((certificate.into_inner(), result.into_inner()))
}

#[cfg(test)]
pub(crate) fn init_state_parameters_from_rng<R>(
    rng: &mut R,
) -> (iota_config::genesis::Genesis, AuthorityKeyPair)
where
    R: rand::CryptoRng,
{
    let dir = iota_macros::nondeterministic!(tempfile::TempDir::new().unwrap());
    let network_config = iota_swarm_config::network_config_builder::ConfigBuilder::new(&dir)
        .rng(rng)
        .build();
    let genesis = network_config.genesis;
    let authority_key = network_config.validator_configs[0]
        .authority_key_pair()
        .copy();

    (genesis, authority_key)
}

pub async fn wait_for_tx(digest: TransactionDigest, state: Arc<AuthorityState>) {
    match timeout(
        WAIT_FOR_TX_TIMEOUT,
        state
            .get_transaction_cache_reader()
            .try_notify_read_executed_effects("", &[digest]),
    )
    .await
    {
        Ok(Ok(_)) => info!(?digest, "digest found"),
        Ok(Err(e)) => panic!("failed to read effects of digest! {e}"),
        Err(e) => {
            warn!(?digest, "digest not found!");
            panic!("timed out waiting for effects of digest! {e}");
        }
    }
}

pub async fn wait_for_all_txes(digests: Vec<TransactionDigest>, state: Arc<AuthorityState>) {
    match timeout(
        WAIT_FOR_TX_TIMEOUT,
        state
            .get_transaction_cache_reader()
            .try_notify_read_executed_effects("", &digests),
    )
    .await
    {
        Ok(Ok(_)) => info!(?digests, "all digests found"),
        Ok(Err(e)) => panic!("failed to read effects of digests! {e}"),
        Err(e) => {
            warn!(?digests, "some digests not found!");
            panic!("timed out waiting for effects of digests! {e}");
        }
    }
}

pub fn create_fake_cert_and_effect_digest<'a>(
    signers: impl Iterator<
        Item = (
            &'a AuthorityName,
            &'a (dyn Signer<AuthoritySignature> + Send + Sync),
        ),
    >,
    committee: &Committee,
) -> (ExecutionDigests, CertifiedTransaction) {
    let transaction = create_fake_transaction();
    let cert = CertifiedTransaction::new(
        transaction.data().clone(),
        signers
            .map(|(name, signer)| {
                AuthoritySignInfo::new(
                    committee.epoch,
                    transaction.data(),
                    Intent::iota_app(IntentScope::SenderSignedTransaction),
                    *name,
                    signer,
                )
            })
            .collect(),
        committee,
    )
    .unwrap();
    let effects = TestEffectsBuilder::new(transaction.data()).build();
    (
        ExecutionDigests::new(*transaction.digest(), effects.digest()),
        cert,
    )
}

pub fn make_transfer_iota_transaction(
    gas_object: ObjectReference,
    recipient: Address,
    amount: Option<u64>,
    sender: Address,
    private_key: &AccountPrivateKey,
    gas_price: u64,
) -> TransactionEnvelope {
    let tx = Transaction::new_transfer_iota(
        recipient,
        sender,
        amount,
        gas_object,
        gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        gas_price,
    );
    to_sender_signed_transaction(tx, private_key)
}

pub fn make_pay_iota_transaction(
    gas_object: ObjectReference,
    coins: Vec<ObjectReference>,
    recipients: Vec<Address>,
    amounts: Vec<u64>,
    sender: Address,
    private_key: &AccountPrivateKey,
    gas_price: u64,
    gas_budget: u64,
) -> TransactionEnvelope {
    let tx = Transaction::new_pay_iota(
        sender, coins, recipients, amounts, gas_object, gas_budget, gas_price,
    )
    .unwrap();
    to_sender_signed_transaction(tx, private_key)
}

pub fn make_transfer_object_transaction(
    object_ref: ObjectReference,
    gas_object: ObjectReference,
    sender: Address,
    private_key: &AccountPrivateKey,
    recipient: Address,
    gas_price: u64,
) -> TransactionEnvelope {
    let tx = Transaction::new_transfer(
        recipient,
        object_ref,
        sender,
        gas_object,
        gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
        gas_price,
    );
    to_sender_signed_transaction(tx, private_key)
}

pub fn make_transfer_object_move_transaction(
    src: Address,
    private_key: &AccountPrivateKey,
    dest: Address,
    object_ref: ObjectReference,
    framework_obj_id: ObjectId,
    gas_object_ref: ObjectReference,
    gas_budget_in_units: u64,
    gas_price: u64,
) -> TransactionEnvelope {
    let args = vec![
        CallArg::ImmutableOrOwned(object_ref),
        CallArg::pure(&AccountAddress::new(dest.into_bytes())),
    ];

    to_sender_signed_transaction(
        Transaction::new_move_call(
            src,
            framework_obj_id,
            Identifier::from_static("object_basics"),
            Identifier::from_static("transfer"),
            Vec::new(),
            gas_object_ref,
            args,
            gas_budget_in_units * gas_price,
            gas_price,
        )
        .unwrap(),
        private_key,
    )
}

/// Make a dummy tx that uses random object refs.
pub fn make_dummy_tx(
    receiver: Address,
    sender: Address,
    sender_sec: &AccountPrivateKey,
) -> TransactionEnvelope {
    TransactionEnvelope::from_data_and_signer(
        Transaction::new_transfer(
            receiver,
            random_object_ref(),
            sender,
            random_object_ref(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * 10,
            10,
        ),
        vec![sender_sec],
    )
}

/// Make a cert using an arbitrarily large committee.
pub fn make_cert_with_large_committee(
    committee: &Committee,
    key_pairs: &[AuthorityKeyPair],
    transaction: &TransactionEnvelope,
) -> CertifiedTransaction {
    // assumes equal weighting.
    let len = committee.voting_rights.len();
    assert_eq!(len, key_pairs.len());
    let count = (len * 2).div_ceil(3);

    let sigs: Vec<_> = key_pairs
        .iter()
        .take(count)
        .map(|key_pair| {
            SignedTransaction::new(
                committee.epoch(),
                transaction.clone().into_data(),
                key_pair,
                AuthorityPublicKeyBytes::from(key_pair.public()),
            )
            .auth_sig()
            .clone()
        })
        .collect();

    let cert = CertifiedTransaction::new(transaction.clone().into_data(), sigs, committee).unwrap();
    cert.verify_signatures_authenticated(
        committee,
        &VerifyParams::from_protocol_config(&ProtocolConfig::get_for_max_version_UNSAFE()),
    )
    .unwrap();
    cert
}

/// Selects which scheduler `ExecutionSchedulerWrapper::new` builds. Both
/// selector variables are set explicitly, so the choice holds regardless of
/// `DEFAULT_USE_EXECUTION_SCHEDULER`. Call this before building the authority.
pub fn set_scheduler_env(use_execution_scheduler: bool) {
    // SAFETY (edition 2021): plain env mutation, no other threads race here.
    if use_execution_scheduler {
        std::env::set_var("ENABLE_EXECUTION_SCHEDULER", "1");
        std::env::remove_var("ENABLE_TRANSACTION_MANAGER");
    } else {
        std::env::set_var("ENABLE_TRANSACTION_MANAGER", "1");
        std::env::remove_var("ENABLE_EXECUTION_SCHEDULER");
    }
}

/// The feature flag that gates a consensus transaction kind, or `None` when
/// the kind is accepted at every protocol version.
///
/// `IotaTxValidator` rejects a gated kind before a block is voted for, and
/// `verify_consensus_transaction` applies the same gate to committed output.
/// The tests for both layers check them against this one table; the
/// exhaustive match forces a decision for every new kind.
#[allow(deprecated)]
pub fn consensus_transaction_feature_gate(
    kind: &ConsensusTransactionKind,
    config: &ProtocolConfig,
) -> Option<bool> {
    match kind {
        ConsensusTransactionKind::CertifiedTransaction(_)
        | ConsensusTransactionKind::CheckpointSignature(_)
        | ConsensusTransactionKind::EndOfPublish(_)
        | ConsensusTransactionKind::CapabilityNotificationV1(_)
        | ConsensusTransactionKind::SignedCapabilityNotificationV1(_)
        | ConsensusTransactionKind::RandomnessDkgMessage(_, _)
        | ConsensusTransactionKind::RandomnessDkgConfirmation(_, _) => None,
        ConsensusTransactionKind::UserTransactionV1(_)
        | ConsensusTransactionKind::OverloadNotificationV1(_, _, _) => {
            Some(config.enable_pcool_flow())
        }
        ConsensusTransactionKind::MisbehaviorReport(_) => Some(config.calculate_validator_scores()),
        // zkLogin JWK support was never enabled; the variant is retained only
        // for serialization compatibility.
        ConsensusTransactionKind::NewJWKFetchedDeprecated => Some(false),
        ConsensusTransactionKind::TransactionDenyRuleProposal(_) => {
            Some(config.enable_pcool_flow())
        }
    }
}

/// A certified checkpoint summary with a placeholder signature, for seeding
/// a test `CheckpointStore`. `end_of_epoch_data` makes it an epoch boundary.
pub fn certified_summary(
    epoch: EpochId,
    sequence_number: u64,
    end_of_epoch_data: Option<EndOfEpochData>,
) -> CertifiedCheckpointSummary {
    let summary = CheckpointSummary {
        epoch,
        sequence_number,
        network_total_transactions: 0,
        contents_digest: Default::default(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: GasCostSummary::default(),
        end_of_epoch_data,
        timestamp_ms: 0,
        version_specific_data: Vec::new(),
        checkpoint_commitments: Vec::new(),
    };
    let sig = AuthorityStrongQuorumSignInfo {
        epoch,
        signature: Default::default(),
        signers_map: Default::default(),
    };
    Envelope::new_from_data_and_sig(summary, sig)
}

/// An executed (non-boundary) checkpoint for seeding a test
/// `CheckpointStore`.
pub fn executed_checkpoint(epoch: EpochId, sequence_number: u64) -> VerifiedCheckpoint {
    VerifiedCheckpoint::new_unchecked(certified_summary(epoch, sequence_number, None))
}

/// Runs `test` on a current-thread runtime whose only blocking thread stays
/// busy until `test` returns, so every closure given to
/// [`tokio::task::spawn_blocking`] in the meantime waits in the queue.
#[cfg(all(test, not(msim)))]
pub(crate) fn run_with_the_blocking_thread_busy<F: std::future::Future>(test: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("a current-thread runtime can be built");
    runtime.block_on(async {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || blocked.recv());
        let output = test.await;
        release
            .send(())
            .expect("the blocking task waits for the release");
        blocker
            .await
            .expect("the blocking task does not panic")
            .expect("the release is sent");
        output
    })
}
