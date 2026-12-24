// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, sync::Arc};

use iota_sdk_types::{
    Address, CheckpointContents, CheckpointContentsDigest, CheckpointDigest, MoveObjectType,
    ObjectId, TransactionDigest, TransactionEffects, TransactionEvents, Version,
};
use serde::{Deserialize, Serialize};
use typed_store_error::TypedStoreError;

use super::{ObjectStore, error::Result};
use crate::{
    base_types::EpochId,
    committee::Committee,
    full_checkpoint_content::{CheckpointData, CheckpointTransaction},
    iota_system_state::{IotaSystemState, IotaSystemStateTrait},
    messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointContentsExt, CheckpointSequenceNumber,
        FullCheckpointContents, VerifiedCheckpoint,
    },
    storage::{get_transaction_input_objects, get_transaction_output_objects},
    transaction::VerifiedTransaction,
};

/// Represents a transaction combined with its effects and events for efficient
/// batch processing
#[derive(Clone, Debug)]
pub struct TransactionWithEffectsAndEvents {
    pub transaction: Arc<VerifiedTransaction>,
    pub effects: TransactionEffects,
    pub events: Option<TransactionEvents>,
}

pub trait ReadStore: ObjectStore {
    // Committee Getters
    //

    fn try_get_committee(&self, epoch: EpochId) -> Result<Option<Arc<Committee>>>;

    /// Non-fallible version of `try_get_committee`.
    fn get_committee(&self, epoch: EpochId) -> Option<Arc<Committee>> {
        self.try_get_committee(epoch)
            .expect("storage access failed")
    }

    // Checkpoint Getters
    //

    /// Get the latest available checkpoint. This is the latest executed
    /// checkpoint.
    ///
    /// All transactions, effects, objects and events are guaranteed to be
    /// available for the returned checkpoint.
    fn try_get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint>;

    /// Non-fallible version of `try_get_latest_checkpoint`.
    fn get_latest_checkpoint(&self) -> VerifiedCheckpoint {
        self.try_get_latest_checkpoint()
            .expect("storage access failed")
    }

    /// Get the latest available checkpoint sequence number. This is the
    /// sequence number of the latest executed checkpoint.
    fn try_get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        let latest_checkpoint = self.try_get_latest_checkpoint()?;
        Ok(latest_checkpoint.sequence_number())
    }

    /// Non-fallible version of `try_get_latest_checkpoint_sequence_number`.
    fn get_latest_checkpoint_sequence_number(&self) -> CheckpointSequenceNumber {
        self.try_get_latest_checkpoint_sequence_number()
            .expect("storage access failed")
    }

    /// Get the epoch of the latest checkpoint
    fn try_get_latest_epoch_id(&self) -> Result<EpochId> {
        let latest_checkpoint = self.try_get_latest_checkpoint()?;
        Ok(latest_checkpoint.epoch())
    }

    /// Non-fallible version of `try_get_latest_epoch_id`.
    fn get_latest_epoch_id(&self) -> EpochId {
        self.try_get_latest_epoch_id()
            .expect("storage access failed")
    }

    /// Get the highest verified checkpoint. This is the highest checkpoint
    /// summary that has been verified, generally by state-sync. Only the
    /// checkpoint header is guaranteed to be present in the store.
    fn try_get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint>;

    /// Non-fallible version of `try_get_highest_verified_checkpoint`.
    fn get_highest_verified_checkpoint(&self) -> VerifiedCheckpoint {
        self.try_get_highest_verified_checkpoint()
            .expect("storage access failed")
    }

    /// The sequence number of the highest verified checkpoint, without the
    /// checkpoint itself.
    ///
    /// For a caller that only compares positions. An implementation holding
    /// the watermark should override this to read it directly, which is a
    /// lookup cheaper and cannot fail to find a checkpoint the watermark
    /// names; the default resolves the checkpoint and so does neither.
    fn try_get_highest_verified_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        Ok(self
            .try_get_highest_verified_checkpoint()?
            .sequence_number())
    }

    /// Non-fallible version of
    /// `try_get_highest_verified_checkpoint_seq_number`.
    fn get_highest_verified_checkpoint_seq_number(&self) -> CheckpointSequenceNumber {
        self.try_get_highest_verified_checkpoint_seq_number()
            .expect("storage access failed")
    }

    /// Get the highest synced checkpoint. This is the highest checkpoint that
    /// has been synced from state-synce. The checkpoint header, contents,
    /// transactions, and effects of this checkpoint are guaranteed to be
    /// present in the store
    fn try_get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint>;

    /// Non-fallible version of `try_get_highest_synced_checkpoint`.
    fn get_highest_synced_checkpoint(&self) -> VerifiedCheckpoint {
        self.try_get_highest_synced_checkpoint()
            .expect("storage access failed")
    }

    /// The sequence number of the highest synced checkpoint, without the
    /// checkpoint itself. See
    /// [`Self::try_get_highest_verified_checkpoint_seq_number`].
    fn try_get_highest_synced_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        Ok(self.try_get_highest_synced_checkpoint()?.sequence_number())
    }

    /// Non-fallible version of `try_get_highest_synced_checkpoint_seq_number`.
    fn get_highest_synced_checkpoint_seq_number(&self) -> CheckpointSequenceNumber {
        self.try_get_highest_synced_checkpoint_seq_number()
            .expect("storage access failed")
    }

    /// Lowest available checkpoint for which transaction and checkpoint data
    /// can be requested.
    ///
    /// Specifically this is the lowest checkpoint for which the following data
    /// can be requested:
    ///  - checkpoints
    ///  - transactions
    ///  - effects
    ///  - events
    ///
    /// For object availability see `get_lowest_available_checkpoint_objects`.
    fn try_get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber>;

    /// Non-fallible version of `try_get_lowest_available_checkpoint`.
    fn get_lowest_available_checkpoint(&self) -> CheckpointSequenceNumber {
        self.try_get_lowest_available_checkpoint()
            .expect("storage access failed")
    }

    fn try_get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> Result<Option<VerifiedCheckpoint>>;

    /// Non-fallible version of `try_get_checkpoint_by_digest`.
    fn get_checkpoint_by_digest(&self, digest: &CheckpointDigest) -> Option<VerifiedCheckpoint> {
        self.try_get_checkpoint_by_digest(digest)
            .expect("storage access failed")
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<VerifiedCheckpoint>>;

    /// Non-fallible version of `try_get_checkpoint_by_sequence_number`.
    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<VerifiedCheckpoint> {
        self.try_get_checkpoint_by_sequence_number(sequence_number)
            .expect("storage access failed")
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<CheckpointContents>>;

    /// Non-fallible version of `try_get_checkpoint_contents_by_digest`.
    fn get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Option<CheckpointContents> {
        self.try_get_checkpoint_contents_by_digest(digest)
            .expect("storage access failed")
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<CheckpointContents>>;

    /// Non-fallible version of
    /// `try_get_checkpoint_contents_by_sequence_number`.
    fn get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<CheckpointContents> {
        self.try_get_checkpoint_contents_by_sequence_number(sequence_number)
            .expect("storage access failed")
    }

    // Transaction Getters
    //

    fn try_get_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<Arc<VerifiedTransaction>>>;

    /// Non-fallible version of `try_get_transaction`.
    fn get_transaction(&self, tx_digest: &TransactionDigest) -> Option<Arc<VerifiedTransaction>> {
        self.try_get_transaction(tx_digest)
            .expect("storage access failed")
    }

    fn try_multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<Arc<VerifiedTransaction>>>> {
        tx_digests
            .iter()
            .map(|digest| self.try_get_transaction(digest))
            .collect::<Result<Vec<_>, _>>()
    }

    /// Non-fallible version of `try_multi_get_transactions`.
    fn multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<Arc<VerifiedTransaction>>> {
        self.try_multi_get_transactions(tx_digests)
            .expect("storage access failed")
    }

    fn try_get_transaction_effects(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<TransactionEffects>>;

    /// Non-fallible version of `try_get_transaction_effects`.
    fn get_transaction_effects(&self, tx_digest: &TransactionDigest) -> Option<TransactionEffects> {
        self.try_get_transaction_effects(tx_digest)
            .expect("storage access failed")
    }

    fn try_multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEffects>>> {
        tx_digests
            .iter()
            .map(|digest| self.try_get_transaction_effects(digest))
            .collect::<Result<Vec<_>, _>>()
    }

    /// Non-fallible version of `try_multi_get_transaction_effects`.
    fn multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffects>> {
        self.try_multi_get_transaction_effects(tx_digests)
            .expect("storage access failed")
    }

    fn try_get_events(&self, digest: &TransactionDigest) -> Result<Option<TransactionEvents>>;

    /// Non-fallible version of `try_get_events`.
    fn get_events(&self, digest: &TransactionDigest) -> Option<TransactionEvents> {
        self.try_get_events(digest).expect("storage access failed")
    }

    fn try_multi_get_events(
        &self,
        digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEvents>>> {
        digests
            .iter()
            .map(|digest| self.try_get_events(digest))
            .collect::<Result<Vec<_>, _>>()
    }

    /// Non-fallible version of `try_multi_get_events`.
    fn multi_get_events(&self, digests: &[TransactionDigest]) -> Vec<Option<TransactionEvents>> {
        self.try_multi_get_events(digests)
            .expect("storage access failed")
    }

    // Extra Checkpoint fetching apis
    //

    /// Get a "full" checkpoint for purposes of state-sync
    /// "full" checkpoints include: header, contents, transactions, effects
    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<FullCheckpointContents>>;

    /// Non-fallible version of
    /// `try_get_full_checkpoint_contents_by_sequence_number`.
    fn get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<FullCheckpointContents> {
        self.try_get_full_checkpoint_contents_by_sequence_number(sequence_number)
            .expect("storage access failed")
    }

    /// Get a "full" checkpoint for purposes of state-sync
    /// "full" checkpoints include: header, contents, transactions, effects
    fn try_get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<FullCheckpointContents>>;

    /// Non-fallible version of `try_get_full_checkpoint_contents`.
    fn get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Option<FullCheckpointContents> {
        self.try_get_full_checkpoint_contents(digest)
            .expect("storage access failed")
    }

    fn try_multi_get_transactions_with_events_and_effects(
        &self,
        transaction_digests: Vec<TransactionDigest>,
    ) -> anyhow::Result<Vec<TransactionWithEffectsAndEvents>> {
        use crate::effects::TransactionEffectsAPI;

        // Batch read all transactions
        let transactions = self
            .try_multi_get_transactions(&transaction_digests)?
            .into_iter()
            .map(|maybe_transaction| {
                maybe_transaction.ok_or_else(|| anyhow::anyhow!("missing transaction"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        // Batch read all effects
        let effects = self
            .try_multi_get_transaction_effects(&transaction_digests)?
            .into_iter()
            .map(|maybe_effects| maybe_effects.ok_or_else(|| anyhow::anyhow!("missing effects")))
            .collect::<anyhow::Result<Vec<_>>>()?;

        // Extract transaction digests for transactions that have events
        let event_tx_digests = transaction_digests
            .iter()
            .zip(effects.iter())
            .filter_map(|(tx_digest, fx)| fx.events_digest().map(|_| *tx_digest))
            .collect::<Vec<_>>();

        // Batch read all events
        let events = self
            .try_multi_get_events(&event_tx_digests)?
            .into_iter()
            .zip(event_tx_digests)
            .map(|(maybe_event, tx_digest)| {
                maybe_event
                    .ok_or_else(|| anyhow::anyhow!("missing event"))
                    .map(|event| (tx_digest, event))
            })
            .collect::<anyhow::Result<HashMap<_, _>>>()?;

        // Collect the final result
        let result = transactions
            .into_iter()
            .zip(effects)
            .map(|(transaction, effects)| {
                let events = effects
                    .events_digest()
                    .and_then(|_| events.get(effects.transaction_digest()).cloned());

                TransactionWithEffectsAndEvents {
                    transaction,
                    effects,
                    events,
                }
            })
            .collect();

        Ok(result)
    }

    /// Returns the transaction with the input objects if
    /// `include_input_objects` and the output objects if
    /// `include_output_objects`; an object list not asked for is empty and is
    /// not read. Fails with a storage error of kind `Missing` if an object
    /// asked for is not in the store.
    fn get_checkpoint_transaction(
        &self,
        tx_with_events_and_effects: TransactionWithEffectsAndEvents,
        include_input_objects: bool,
        include_output_objects: bool,
    ) -> anyhow::Result<CheckpointTransaction> {
        let input_objects = if include_input_objects {
            get_transaction_input_objects(&self, &tx_with_events_and_effects.effects)?
        } else {
            Vec::new()
        };
        let output_objects = if include_output_objects {
            get_transaction_output_objects(&self, &tx_with_events_and_effects.effects)?
        } else {
            Vec::new()
        };

        let full_transaction = CheckpointTransaction {
            transaction: (*tx_with_events_and_effects.transaction).clone().into(),
            effects: tx_with_events_and_effects.effects,
            events: tx_with_events_and_effects.events,
            input_objects,
            output_objects,
        };

        Ok(full_transaction)
    }

    /// Stream checkpoint transactions individually to avoid large memory
    /// footprint. Each transaction carries the objects asked for, as in
    /// [`Self::get_checkpoint_transaction`].
    fn stream_checkpoint_transactions(
        &self,
        checkpoint_contents: CheckpointContents,
        include_input_objects: bool,
        include_output_objects: bool,
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = anyhow::Result<CheckpointTransaction>> + Send + '_>,
    >
    where
        Self: Sync,
    {
        Box::pin(async_stream::stream! {
            let transaction_digests = checkpoint_contents
                .iter()
                .map(|execution_digests| execution_digests.transaction)
                .collect::<Vec<_>>();

            let txs_with_events_and_effects = self
                .try_multi_get_transactions_with_events_and_effects(transaction_digests)?;

            for tx_with_events_and_effects in txs_with_events_and_effects {
                yield self.get_checkpoint_transaction(
                    tx_with_events_and_effects,
                    include_input_objects,
                    include_output_objects,
                );
            }
        })
    }

    // Fetch all checkpoint data
    // TODO fix return type to not be anyhow
    fn try_get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> anyhow::Result<CheckpointData> {
        let transaction_digests = checkpoint_contents
            .iter()
            .map(|execution_digests| execution_digests.transaction)
            .collect::<Vec<_>>();

        let txs_with_events_and_effects =
            self.try_multi_get_transactions_with_events_and_effects(transaction_digests)?;

        let mut transactions = Vec::with_capacity(txs_with_events_and_effects.len());
        for tx_with_events_and_effects in txs_with_events_and_effects {
            transactions.push(self.get_checkpoint_transaction(
                tx_with_events_and_effects,
                true,
                true,
            )?);
        }

        let checkpoint_data = CheckpointData {
            checkpoint_summary: checkpoint.into(),
            checkpoint_contents,
            transactions,
        };

        Ok(checkpoint_data)
    }

    /// Non-fallible version of `try_get_checkpoint_data`.
    fn get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> CheckpointData {
        self.try_get_checkpoint_data(checkpoint, checkpoint_contents)
            .expect("storage access failed")
    }
}

impl<T: ReadStore + ?Sized> ReadStore for &T {
    fn try_get_committee(&self, epoch: EpochId) -> Result<Option<Arc<Committee>>> {
        (*self).try_get_committee(epoch)
    }

    fn try_get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (*self).try_get_latest_checkpoint()
    }

    fn try_get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        (*self).try_get_latest_checkpoint_sequence_number()
    }

    fn try_get_latest_epoch_id(&self) -> Result<EpochId> {
        (*self).try_get_latest_epoch_id()
    }

    fn try_get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (*self).try_get_highest_verified_checkpoint()
    }

    fn try_get_highest_verified_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        (*self).try_get_highest_verified_checkpoint_seq_number()
    }

    fn try_get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (*self).try_get_highest_synced_checkpoint()
    }

    fn try_get_highest_synced_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        (*self).try_get_highest_synced_checkpoint_seq_number()
    }

    fn try_get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber> {
        (*self).try_get_lowest_available_checkpoint()
    }

    fn try_get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> Result<Option<VerifiedCheckpoint>> {
        (*self).try_get_checkpoint_by_digest(digest)
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<VerifiedCheckpoint>> {
        (*self).try_get_checkpoint_by_sequence_number(sequence_number)
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<CheckpointContents>> {
        (*self).try_get_checkpoint_contents_by_digest(digest)
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<CheckpointContents>> {
        (*self).try_get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<Arc<VerifiedTransaction>>> {
        (*self).try_get_transaction(tx_digest)
    }

    fn try_multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<Arc<VerifiedTransaction>>>> {
        (*self).try_multi_get_transactions(tx_digests)
    }

    fn try_get_transaction_effects(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<TransactionEffects>> {
        (*self).try_get_transaction_effects(tx_digest)
    }

    fn try_multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEffects>>> {
        (*self).try_multi_get_transaction_effects(tx_digests)
    }

    fn try_get_events(&self, digest: &TransactionDigest) -> Result<Option<TransactionEvents>> {
        (*self).try_get_events(digest)
    }

    fn try_multi_get_events(
        &self,
        digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEvents>>> {
        (*self).try_multi_get_events(digests)
    }

    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<FullCheckpointContents>> {
        (*self).try_get_full_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<FullCheckpointContents>> {
        (*self).try_get_full_checkpoint_contents(digest)
    }

    fn try_get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> anyhow::Result<CheckpointData> {
        (*self).try_get_checkpoint_data(checkpoint, checkpoint_contents)
    }
}

impl<T: ReadStore + ?Sized> ReadStore for Box<T> {
    fn try_get_committee(&self, epoch: EpochId) -> Result<Option<Arc<Committee>>> {
        (**self).try_get_committee(epoch)
    }

    fn try_get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).try_get_latest_checkpoint()
    }

    fn try_get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_latest_checkpoint_sequence_number()
    }

    fn try_get_latest_epoch_id(&self) -> Result<EpochId> {
        (**self).try_get_latest_epoch_id()
    }

    fn try_get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).try_get_highest_verified_checkpoint()
    }

    fn try_get_highest_verified_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_highest_verified_checkpoint_seq_number()
    }

    fn try_get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).try_get_highest_synced_checkpoint()
    }

    fn try_get_highest_synced_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_highest_synced_checkpoint_seq_number()
    }

    fn try_get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_lowest_available_checkpoint()
    }

    fn try_get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> Result<Option<VerifiedCheckpoint>> {
        (**self).try_get_checkpoint_by_digest(digest)
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<VerifiedCheckpoint>> {
        (**self).try_get_checkpoint_by_sequence_number(sequence_number)
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<CheckpointContents>> {
        (**self).try_get_checkpoint_contents_by_digest(digest)
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<CheckpointContents>> {
        (**self).try_get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<Arc<VerifiedTransaction>>> {
        (**self).try_get_transaction(tx_digest)
    }

    fn try_multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<Arc<VerifiedTransaction>>>> {
        (**self).try_multi_get_transactions(tx_digests)
    }

    fn try_get_transaction_effects(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<TransactionEffects>> {
        (**self).try_get_transaction_effects(tx_digest)
    }

    fn try_multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEffects>>> {
        (**self).try_multi_get_transaction_effects(tx_digests)
    }

    fn try_get_events(&self, digest: &TransactionDigest) -> Result<Option<TransactionEvents>> {
        (**self).try_get_events(digest)
    }

    fn try_multi_get_events(
        &self,
        digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEvents>>> {
        (**self).try_multi_get_events(digests)
    }

    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<FullCheckpointContents>> {
        (**self).try_get_full_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<FullCheckpointContents>> {
        (**self).try_get_full_checkpoint_contents(digest)
    }

    fn try_get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> anyhow::Result<CheckpointData> {
        (**self).try_get_checkpoint_data(checkpoint, checkpoint_contents)
    }
}

impl<T: ReadStore + ?Sized> ReadStore for Arc<T> {
    fn try_get_committee(&self, epoch: EpochId) -> Result<Option<Arc<Committee>>> {
        (**self).try_get_committee(epoch)
    }

    fn try_get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).try_get_latest_checkpoint()
    }

    fn try_get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_latest_checkpoint_sequence_number()
    }

    fn try_get_latest_epoch_id(&self) -> Result<EpochId> {
        (**self).try_get_latest_epoch_id()
    }

    fn try_get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).try_get_highest_verified_checkpoint()
    }

    fn try_get_highest_verified_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_highest_verified_checkpoint_seq_number()
    }

    fn try_get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).try_get_highest_synced_checkpoint()
    }

    fn try_get_highest_synced_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_highest_synced_checkpoint_seq_number()
    }

    fn try_get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber> {
        (**self).try_get_lowest_available_checkpoint()
    }

    fn try_get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> Result<Option<VerifiedCheckpoint>> {
        (**self).try_get_checkpoint_by_digest(digest)
    }

    fn try_get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<VerifiedCheckpoint>> {
        (**self).try_get_checkpoint_by_sequence_number(sequence_number)
    }

    fn try_get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<CheckpointContents>> {
        (**self).try_get_checkpoint_contents_by_digest(digest)
    }

    fn try_get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<CheckpointContents>> {
        (**self).try_get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_transaction(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<Arc<VerifiedTransaction>>> {
        (**self).try_get_transaction(tx_digest)
    }

    fn try_multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<Arc<VerifiedTransaction>>>> {
        (**self).try_multi_get_transactions(tx_digests)
    }

    fn try_get_transaction_effects(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<TransactionEffects>> {
        (**self).try_get_transaction_effects(tx_digest)
    }

    fn try_multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEffects>>> {
        (**self).try_multi_get_transaction_effects(tx_digests)
    }

    fn try_get_events(&self, digest: &TransactionDigest) -> Result<Option<TransactionEvents>> {
        (**self).try_get_events(digest)
    }

    fn try_multi_get_events(
        &self,
        digests: &[TransactionDigest],
    ) -> Result<Vec<Option<TransactionEvents>>> {
        (**self).try_multi_get_events(digests)
    }

    fn try_get_full_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<FullCheckpointContents>> {
        (**self).try_get_full_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn try_get_full_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<FullCheckpointContents>> {
        (**self).try_get_full_checkpoint_contents(digest)
    }

    fn try_get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> anyhow::Result<CheckpointData> {
        (**self).try_get_checkpoint_data(checkpoint, checkpoint_contents)
    }
}

/// Epoch information structure for indexing.
///
/// Contains metadata about an epoch including timing, checkpoints, protocol
/// version, and a snapshot of the system state at the start of the epoch.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct EpochInfo {
    pub epoch: u64,
    pub protocol_version: u64,
    pub start_timestamp_ms: u64,
    pub end_timestamp_ms: Option<u64>,
    pub start_checkpoint: u64,
    pub end_checkpoint: Option<u64>,
    pub reference_gas_price: u64,
    /// `IotaSystemState` of object `0x5` right after the AdvanceEpoch tx of
    /// the previous epoch (or the genesis tx for epoch 0).
    pub system_state: crate::iota_system_state::IotaSystemState,
}

/// Epoch information structure for indexing.
///
/// Stores only the start-of-epoch identity (`epoch`, `start_checkpoint`,
/// `start_timestamp_ms`, `system_state`) plus the close-of-epoch
/// `epoch_close_proof`. Everything derivable from those — `protocol_version`,
/// `reference_gas_price`, `end_timestamp_ms`, `end_checkpoint` — is a method,
/// not a stored field.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpochInfoV2 {
    pub epoch: u64,
    pub start_checkpoint: CheckpointSequenceNumber,
    pub start_timestamp_ms: u64,
    /// `IotaSystemState` of object `0x5` at this epoch's start.
    pub system_state: IotaSystemState,
    /// Close-of-epoch proof bundle; `None` until this epoch's boundary is
    /// indexed. The row is finalized exactly when this is `Some`.
    pub epoch_close_proof: Option<EpochInfoV1Entry>,
}

impl EpochInfoV2 {
    /// Whether this epoch's boundary has been indexed.
    pub fn is_finalized(&self) -> bool {
        self.epoch_close_proof.is_some()
    }

    /// Protocol version in effect this epoch (from the start system state).
    pub fn protocol_version(&self) -> u64 {
        self.system_state.protocol_version()
    }

    /// Reference gas price for this epoch (from the start system state).
    pub fn reference_gas_price(&self) -> u64 {
        self.system_state.reference_gas_price()
    }

    /// Timestamp of this epoch's last checkpoint; `None` until finalized.
    pub fn end_timestamp_ms(&self) -> Option<u64> {
        self.epoch_close_proof
            .as_ref()
            .map(|entry| entry.last_checkpoint_summary.data().timestamp_ms)
    }

    /// This epoch's last checkpoint sequence number; `None` until finalized.
    pub fn end_checkpoint(&self) -> Option<CheckpointSequenceNumber> {
        self.epoch_close_proof
            .as_ref()
            .map(|entry| entry.last_checkpoint_summary.data().sequence_number())
    }
}

/// Per-epoch entry of the snapshot `EPOCH_INFO` file. Every field is anchored
/// to the certified `last_checkpoint_summary`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpochInfoV1Entry {
    /// Certified summary of this epoch's closing checkpoint — the signed
    /// anchor every other field is proven against.
    pub last_checkpoint_summary: CertifiedCheckpointSummary,
    /// Contents of that closing checkpoint; `hash == last_checkpoint_summary`'s
    /// `contents_digest`.
    pub last_checkpoint_contents: CheckpointContents,
    /// Effects of the epoch-change tx (the last tx of the closing checkpoint);
    /// its `(transaction, effects)` digest pair is the last entry of
    /// `last_checkpoint_contents`.
    pub end_of_epoch_tx_effects: TransactionEffects,
    /// Events from the epoch-change tx (carries `SystemEpochInfoEvent`); `hash
    /// == end_of_epoch_tx_effects.events_digest`, or empty on safe-mode
    /// boundaries where that digest is `None`.
    pub end_of_epoch_tx_events: TransactionEvents,
    /// Raw serialized bytes of system-state wrapper object and its inner
    /// system-state object as written by this boundary — the next epoch's
    /// start state. Each object's digest matches a written-object entry in
    /// `end_of_epoch_tx_effects`.
    pub next_epoch_start_system_state_objects: Vec<Vec<u8>>,
}

#[derive(Clone)]
pub struct AccountOwnedObjectInfo {
    pub owner: Address,
    pub object_id: ObjectId,
    pub version: Version,
    pub object_type: MoveObjectType,
}

/// Opaque cursor for seeking in the `owner` index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedObjectCursor {
    pub object_type_identifier: u64,
    pub object_type_params: u64,
    pub inverted_balance: Option<u64>,
    pub object_id: ObjectId,
}

/// Names a snapshot of the indexes that a paginated query reads all its pages
/// from, so that the pages do not change while the node keeps indexing new
/// checkpoints. Only the node that took the snapshot knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSnapshotRef {
    /// Tells this node's snapshots apart from those of another node or of an
    /// earlier run of this one.
    pub node: u64,
    /// The latest indexed checkpoint the snapshot covers.
    pub checkpoint: CheckpointSequenceNumber,
}

pub type OwnedObjectIteratorItem =
    Result<(AccountOwnedObjectInfo, OwnedObjectCursor), TypedStoreError>;

pub type DynamicFieldIteratorItem = Result<DynamicFieldKey, TypedStoreError>;

/// An account a public key is attached to, from the account key index.
pub type AccountKeyIteratorItem = Result<ObjectId, TypedStoreError>;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct DynamicFieldKey {
    pub parent: ObjectId,
    pub field_id: ObjectId,
}

impl DynamicFieldKey {
    pub fn new<P: Into<ObjectId>>(parent: P, field_id: ObjectId) -> Self {
        Self {
            parent: parent.into(),
            field_id,
        }
    }
}

/// Coin info including optional regulated coin metadata.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct CoinInfo {
    pub coin_metadata_object_id: Option<ObjectId>,
    pub treasury_object_id: Option<ObjectId>,
    pub regulated_coin_metadata_object_id: Option<ObjectId>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct PackageVersionKey {
    pub original_package_id: ObjectId,
    pub version: u64,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct PackageVersionInfo {
    pub storage_id: ObjectId,
}

pub type PackageVersionIteratorItem =
    Result<(PackageVersionKey, PackageVersionInfo), TypedStoreError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        effects::TestEffectsBuilder, storage::shared_in_memory_store::SharedInMemoryStore,
        utils::create_fake_transaction,
    };

    #[test]
    fn checkpoint_transaction_without_objects_reads_no_object() {
        let transaction = create_fake_transaction();
        let effects = TestEffectsBuilder::new(transaction.data()).build();
        let transaction = TransactionWithEffectsAndEvents {
            transaction: Arc::new(VerifiedTransaction::new_unchecked(transaction)),
            effects,
            events: None,
        };

        // `SharedInMemoryStore` panics on any object read.
        let transaction = SharedInMemoryStore::default()
            .get_checkpoint_transaction(transaction, false, false)
            .unwrap();

        assert!(transaction.input_objects.is_empty());
        assert!(transaction.output_objects.is_empty());
    }
}
