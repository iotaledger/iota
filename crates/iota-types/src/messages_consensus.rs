// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::hash_map::DefaultHasher,
    fmt::{Debug, Formatter},
    hash::{Hash, Hasher},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use byteorder::{BigEndian, ReadBytesExt};
use fastcrypto::{error::FastCryptoResult, groups::bls12381, hash::HashFunction};
use fastcrypto_threshold::dkg_v1;
use iota_sdk_types::{
    DenyRuleSet, DenyRuleSetKind, Digest, MisbehaviorReportDigest, ObjectReference,
    SenderSignedTransaction, TransactionDigest, crypto::IntentScope,
};
use once_cell::sync::OnceCell;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{
    attestation::{Attestation, AttestedTransaction},
    base_types::{AuthorityName, ConciseableName},
    crypto::{AuthoritySignature, DefaultHash, default_hash},
    message_envelope::{Envelope, Message, VerifiedEnvelope},
    messages_checkpoint::{CheckpointSequenceNumber, CheckpointSignatureMessage},
    supported_protocol_versions::{
        Chain, SupportedProtocolVersions, SupportedProtocolVersionsWithHashes,
    },
    transaction::{CertifiedTransaction, TransactionEnvelope},
};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConsensusTransaction {
    /// Encodes an u64 unique tracking id to allow us trace a message between
    /// IOTA and consensus. Use an byte array instead of u64 to ensure stable
    /// serialization.
    pub tracking_id: [u8; 8],
    pub kind: ConsensusTransactionKind,
}

#[derive(Serialize, Deserialize, Clone, Hash, PartialEq, Eq, Ord, PartialOrd)]
pub enum ConsensusTransactionKey {
    Certificate(TransactionDigest),
    CheckpointSignature(AuthorityName, CheckpointSequenceNumber),
    EndOfPublish(AuthorityName),
    CapabilityNotification(AuthorityName, u64 /* generation */),
    #[deprecated(note = "Authenticator state (JWK) is deprecated and was never enabled on IOTA")]
    NewJWKFetchedDeprecated,
    RandomnessDkgMessage(AuthorityName),
    RandomnessDkgConfirmation(AuthorityName),
    MisbehaviorReport(
        AuthorityName,
        MisbehaviorReportDigest,
        CheckpointSequenceNumber,
    ),
    /// P-COOL user transaction key (by transaction digest).
    UserTransaction(TransactionDigest),
    OverloadNotificationV1(AuthorityName, u64 /* generation */),
    TransactionDenyRuleProposal(AuthorityName, u64 /* generation */),
    // New entries should be added at the end to preserve serialization compatibility. DO NOT
    // CHANGE THE ORDER OF EXISTING ENTRIES!
}

impl Debug for ConsensusTransactionKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Certificate(digest) => write!(f, "Certificate({digest})"),
            Self::CheckpointSignature(name, seq) => {
                write!(f, "CheckpointSignature({:?}, {:?})", name.concise(), seq)
            }
            Self::EndOfPublish(name) => write!(f, "EndOfPublish({:?})", name.concise()),
            Self::CapabilityNotification(name, generation) => write!(
                f,
                "CapabilityNotification({:?}, {:?})",
                name.concise(),
                generation
            ),
            #[allow(deprecated)]
            Self::NewJWKFetchedDeprecated => {
                write!(
                    f,
                    "NewJWKFetched(deprecated: Authenticator state (JWK) is deprecated and was never enabled on IOTA)"
                )
            }
            Self::RandomnessDkgMessage(name) => {
                write!(f, "RandomnessDkgMessage({:?})", name.concise())
            }
            Self::RandomnessDkgConfirmation(name) => {
                write!(f, "RandomnessDkgConfirmation({:?})", name.concise())
            }
            Self::MisbehaviorReport(name, digest, checkpoint_seq) => {
                write!(
                    f,
                    "MisbehaviorReport({:?}, {:?}, {:?})",
                    name.concise(),
                    digest,
                    checkpoint_seq
                )
            }
            Self::UserTransaction(digest) => write!(f, "UserTransaction({digest:?})"),
            Self::OverloadNotificationV1(name, generation) => {
                write!(
                    f,
                    "OverloadNotificationV1({:?}, gen={generation:?})",
                    name.concise()
                )
            }
            Self::TransactionDenyRuleProposal(name, generation) => {
                write!(
                    f,
                    "TransactionDenyRuleProposal({:?}, gen={generation:?})",
                    name.concise()
                )
            }
        }
    }
}

pub type SignedAuthorityCapabilitiesV1 = Envelope<AuthorityCapabilitiesV1, AuthoritySignature>;

pub type VerifiedAuthorityCapabilitiesV1 =
    VerifiedEnvelope<AuthorityCapabilitiesV1, AuthoritySignature>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuthorityCapabilitiesDigest(Digest);

impl AuthorityCapabilitiesDigest {
    pub const fn new(digest: [u8; 32]) -> Self {
        Self(Digest::new(digest))
    }
}

impl Debug for AuthorityCapabilitiesDigest {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AuthorityCapabilitiesDigest")
            .field(&self.0)
            .finish()
    }
}

/// Used to advertise capabilities of each authority via consensus. This allows
/// validators to negotiate the creation of the ChangeEpoch transaction.
#[derive(Serialize, Deserialize, Clone, Hash)]
pub struct AuthorityCapabilitiesV1 {
    /// Originating authority - must match transaction source authority from
    /// consensus or the signature of a non-committee active validator.
    pub authority: AuthorityName,
    /// Generation number set by sending authority. Used to determine which of
    /// multiple AuthorityCapabilities messages from the same authority is
    /// the most recent.
    ///
    /// (Currently, we just set this to the current time in milliseconds since
    /// the epoch, but this should not be interpreted as a timestamp.)
    pub generation: u64,

    /// ProtocolVersions that the authority supports, including the hash of the
    /// serialized ProtocolConfig of that authority per version.
    pub supported_protocol_versions: SupportedProtocolVersionsWithHashes,

    /// The ObjectRefs of all versions of system packages that the validator
    /// possesses. Used to determine whether to do a framework/movestdlib
    /// upgrade.
    pub available_system_packages: Vec<ObjectReference>,
}

impl Message for AuthorityCapabilitiesV1 {
    type DigestType = AuthorityCapabilitiesDigest;
    const SCOPE: IntentScope = IntentScope::AuthorityCapabilities;

    fn digest(&self) -> Self::DigestType {
        // Ensure deterministic serialization for digest
        let mut hasher = DefaultHash::new();
        let serialized = bcs::to_bytes(&self).expect("BCS should not fail");
        hasher.update(&serialized);
        AuthorityCapabilitiesDigest::new(<[u8; 32]>::from(hasher.finalize()))
    }
}

impl Debug for AuthorityCapabilitiesV1 {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityCapabilities")
            .field("authority", &self.authority.concise())
            .field("generation", &self.generation)
            .field(
                "supported_protocol_versions",
                &self.supported_protocol_versions,
            )
            .field("available_system_packages", &self.available_system_packages)
            .finish()
    }
}

impl AuthorityCapabilitiesV1 {
    pub fn new(
        authority: AuthorityName,
        chain: Chain,
        supported_protocol_versions: SupportedProtocolVersions,
        available_system_packages: Vec<ObjectReference>,
    ) -> Self {
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("IOTA did not exist prior to 1970")
            .as_millis()
            .try_into()
            .expect("This build of iota is not supported in the year 500,000,000");
        Self {
            authority,
            generation,
            supported_protocol_versions:
                SupportedProtocolVersionsWithHashes::from_supported_versions(
                    supported_protocol_versions,
                    chain,
                ),
            available_system_packages,
        }
    }
}

impl SignedAuthorityCapabilitiesV1 {
    /// Key under which a successful signature verification of this message is
    /// cached. Covers the signature, so a cache hit never vouches for a
    /// signature that was not itself verified.
    pub fn cache_digest(&self, epoch: u64) -> AuthorityCapabilitiesDigest {
        let signed_data_with_epoch = (self.data(), self.auth_sig(), epoch);

        // Ensure deterministic serialization for digest
        let mut hasher = DefaultHash::new();
        let serialized = bcs::to_bytes(&signed_data_with_epoch).expect("BCS should not fail");
        hasher.update(&serialized);
        AuthorityCapabilitiesDigest::new(<[u8; 32]>::from(hasher.finalize()))
    }
}

/// A validator's full-state proposal for the network transaction deny rules,
/// announced through consensus.
///
/// Each proposal carries the authority's complete proposed rule set; the latest
/// generation per authority supersedes earlier ones. The active rule set the
/// network enforces is the stake-weighted aggregate of all current proposals.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransactionDenyRuleProposal {
    /// The authority announcing this proposal.
    pub authority: AuthorityName,
    /// Per-authority counter used to deduplicate proposals; a higher generation
    /// supersedes earlier proposals from the same authority.
    pub generation: u64,
    /// The complete set of rules this authority proposes.
    pub proposed_rules: DenyRuleSet,
}

impl TransactionDenyRuleProposal {
    /// Creates a proposal with a wall-clock generation, so a resubmission
    /// supersedes this authority's earlier proposals. Pass the generation of
    /// this authority's currently recorded proposal (if any) so the new one
    /// stays newer even after a backward wall-clock step.
    pub fn new(
        authority: AuthorityName,
        proposed_rules: DenyRuleSet,
        last_generation: Option<u64>,
    ) -> Self {
        Self {
            authority,
            generation: next_deny_rule_proposal_generation(last_generation),
            proposed_rules,
        }
    }
}

/// The generation of a new deny rule proposal: the current wall-clock time in
/// milliseconds, or one more than `last_generation` if the clock is not past
/// it, so the new proposal always supersedes the last one.
fn next_deny_rule_proposal_generation(last_generation: Option<u64>) -> u64 {
    let now: u64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("IOTA did not exist prior to 1970")
        .as_millis()
        .try_into()
        .expect("This build of iota is not supported in the year 500,000,000");
    now.max(last_generation.map_or(0, |g| g.saturating_add(1)))
}

/// A validator's full-state proposal for the network transaction deny rules,
/// holding the rule set at a version later than the first.
///
/// Sent instead of [`TransactionDenyRuleProposal`] in epochs whose protocol
/// config sets `transaction_deny_rules_v2`. The latest generation per
/// authority supersedes earlier ones, as for the first version.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransactionDenyRuleProposalV2 {
    /// The authority announcing this proposal.
    pub authority: AuthorityName,
    /// Per-authority counter used to deduplicate proposals; a higher generation
    /// supersedes earlier proposals from the same authority.
    pub generation: u64,
    /// The complete set of rules this authority proposes.
    pub proposed_rules: DenyRuleSetKind,
}

impl TransactionDenyRuleProposalV2 {
    /// Creates a proposal with a wall-clock generation, like
    /// [`TransactionDenyRuleProposal::new`].
    pub fn new(
        authority: AuthorityName,
        proposed_rules: impl Into<DenyRuleSetKind>,
        last_generation: Option<u64>,
    ) -> Self {
        Self {
            authority,
            generation: next_deny_rule_proposal_generation(last_generation),
            proposed_rules: proposed_rules.into(),
        }
    }
}

impl From<TransactionDenyRuleProposal> for TransactionDenyRuleProposalV2 {
    fn from(proposal: TransactionDenyRuleProposal) -> Self {
        Self {
            authority: proposal.authority,
            generation: proposal.generation,
            proposed_rules: proposal.proposed_rules.into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ConsensusTransactionKind {
    CertifiedTransaction(Box<CertifiedTransaction>),
    CheckpointSignature(Box<CheckpointSignatureMessage>),
    EndOfPublish(AuthorityName),

    CapabilityNotificationV1(AuthorityCapabilitiesV1),
    SignedCapabilityNotificationV1(SignedAuthorityCapabilitiesV1),

    #[deprecated(note = "Authenticator state (JWK) is deprecated and was never enabled on IOTA")]
    NewJWKFetchedDeprecated,

    // DKG is used to generate keys for use in the random beacon protocol.
    // `RandomnessDkgMessage` is sent out at start-of-epoch to initiate the process.
    // Contents are a serialized `fastcrypto_threshold::dkg::Message`.
    RandomnessDkgMessage(AuthorityName, Vec<u8>),
    // `RandomnessDkgConfirmation` is the second DKG message, sent as soon as a threshold amount
    // of `RandomnessDkgMessages` have been received locally, to complete the key generation
    // process. Contents are a serialized `fastcrypto_threshold::dkg::Confirmation`.
    RandomnessDkgConfirmation(AuthorityName, Vec<u8>),
    MisbehaviorReport(VersionedMisbehaviorReport),
    /// P-COOL user transaction. Raw, uncertified transaction submitted
    /// directly to consensus without pre-consensus object locking.
    /// Conflicts are resolved post-consensus.
    UserTransactionV1(Box<AttestedTransaction>),
    OverloadNotificationV1(
        AuthorityName,
        u64, // generation
        u8,  // percentage
    ),
    /// A validator's full-state deny rule proposal. Unsigned: the sender is
    /// authenticated as the consensus block author and must match
    /// `TransactionDenyRuleProposal::authority`.
    TransactionDenyRuleProposal(TransactionDenyRuleProposal),
    /// A validator's full-state deny rule proposal with the switches named in
    /// one set. Unsigned, authenticated like `TransactionDenyRuleProposal`.
    TransactionDenyRuleProposalV2(TransactionDenyRuleProposalV2),
    // New entries should be added at the end to preserve serialization compatibility. DO NOT
    // CHANGE THE ORDER OF EXISTING ENTRIES!
}

impl ConsensusTransactionKind {
    // NOTE: Keep every match in this impl exhaustive (no `_` arm) so a new
    // `ConsensusTransactionKind` variant must be classified here rather
    // than being silently mishandled.

    /// Helper that applies the matching projection to the underlying certified
    /// or raw user transaction, or `None` for internal consensus messages.
    fn map_cert_or_raw_user_tx<'a, R>(
        &'a self,
        certified: impl FnOnce(&'a CertifiedTransaction) -> R,
        raw: impl FnOnce(&'a TransactionEnvelope) -> R,
    ) -> Option<R> {
        match self {
            Self::CertifiedTransaction(c) => Some(certified(c)),
            Self::UserTransactionV1(t) => Some(raw(&t.transaction)),
            Self::CheckpointSignature(_)
            | Self::EndOfPublish(_)
            | Self::CapabilityNotificationV1(_)
            | Self::SignedCapabilityNotificationV1(_)
            | Self::RandomnessDkgMessage(..)
            | Self::RandomnessDkgConfirmation(..)
            | Self::MisbehaviorReport(_)
            | Self::OverloadNotificationV1(..)
            | Self::TransactionDenyRuleProposal(_)
            | Self::TransactionDenyRuleProposalV2(_) => None,
            #[allow(deprecated)]
            Self::NewJWKFetchedDeprecated => None,
        }
    }

    /// The signed transaction of the underlying certified or raw user
    /// transaction, or `None` for internal consensus messages.
    pub fn as_sender_signed_transaction(&self) -> Option<&SenderSignedTransaction> {
        self.map_cert_or_raw_user_tx(|c| c.data(), |t| t.data())
    }

    /// The (cached) transaction digest of the underlying certified or raw
    /// user transaction, or `None` for internal consensus messages.
    pub fn transaction_digest(&self) -> Option<TransactionDigest> {
        self.map_cert_or_raw_user_tx(|c| *c.digest(), |t| *t.digest())
    }

    /// Returns the raw, uncertified user transaction together with its
    /// attestation (`Some` when it was attested), or `None` for any other
    /// kind. Certified user transactions are not included here.
    pub fn as_user_transaction_with_attestation(
        &self,
    ) -> Option<(&TransactionEnvelope, Option<&Attestation>)> {
        match self {
            Self::UserTransactionV1(t) => Some((&t.transaction, t.attestation.as_ref())),
            Self::CertifiedTransaction(_)
            | Self::CheckpointSignature(_)
            | Self::EndOfPublish(_)
            | Self::CapabilityNotificationV1(_)
            | Self::SignedCapabilityNotificationV1(_)
            | Self::RandomnessDkgMessage(..)
            | Self::RandomnessDkgConfirmation(..)
            | Self::MisbehaviorReport(_)
            | Self::OverloadNotificationV1(..)
            | Self::TransactionDenyRuleProposal(_)
            | Self::TransactionDenyRuleProposalV2(_) => None,
            #[allow(deprecated)]
            Self::NewJWKFetchedDeprecated => None,
        }
    }

    /// Returns the raw, uncertified user transaction (`UserTransactionV1`)
    /// submitted directly to consensus, or `None` for any other kind.
    /// Certified user transactions are not included here.
    pub fn as_user_transaction(&self) -> Option<&TransactionEnvelope> {
        self.as_user_transaction_with_attestation().map(|(t, _)| t)
    }

    /// Returns `true` only for a raw, uncertified user transaction
    /// (`UserTransactionV1`) submitted directly to consensus. Certified user
    /// transactions are not included here.
    pub fn is_user_transaction(&self) -> bool {
        self.as_user_transaction().is_some()
    }

    /// Returns `true` for the randomness DKG messages
    /// (`RandomnessDkgMessage` and `RandomnessDkgConfirmation`).
    pub fn is_dkg(&self) -> bool {
        match self {
            Self::RandomnessDkgMessage(_, _) | Self::RandomnessDkgConfirmation(_, _) => true,
            Self::UserTransactionV1(_)
            | Self::CertifiedTransaction(_)
            | Self::CheckpointSignature(_)
            | Self::EndOfPublish(_)
            | Self::CapabilityNotificationV1(_)
            | Self::SignedCapabilityNotificationV1(_)
            | Self::MisbehaviorReport(_)
            | Self::OverloadNotificationV1(..)
            | Self::TransactionDenyRuleProposal(_)
            | Self::TransactionDenyRuleProposalV2(_) => false,
            #[allow(deprecated)]
            Self::NewJWKFetchedDeprecated => false,
        }
    }
}

/// A misbehavior report carrying a versioned payload plus a memoized digest.
///
/// Wire format is BCS over the `Serialize`-derived fields in declaration order:
/// `authority || payload || generation`. This exactly matches the pre-refactor
/// `ConsensusTransactionKind::MisbehaviorReport(AuthorityName,
/// VersionedMisbehaviorReport { payload }, CheckpointSequenceNumber)` 3-tuple
/// — see `tests::misbehavior_report_wire_format_unchanged` which pins the
/// equivalence. Reordering or inserting any non-`skip` field here would change
/// the consensus wire format and halt a running testnet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionedMisbehaviorReport {
    /// Originating authority — must match the transaction source authority
    /// from consensus. Verified at the consensus boundary.
    pub authority: AuthorityName,
    /// Versioned payload of the misbehavior report.
    pub payload: MisbehaviorObservations,
    /// Generation number set by the sending authority. Used to identify the
    /// most recent report from each authority. Currently set to the
    /// checkpoint sequence number at which the report was generated.
    pub generation: u64,
    #[serde(skip)]
    digest: OnceCell<MisbehaviorReportDigest>,
}

/// Versioned per-authority misbehavior observations. New variants get their
/// own named-field payload type (`MisbehaviorObservationsV2`,
/// `MisbehaviorObservationsV3`, ...) so the wire schema stays compile-time
/// checked. Also serves as the in-memory representation in
/// `MisbehaviorMonitor` / `ReportAggregator`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MisbehaviorObservations {
    V1(MisbehaviorObservationsV1),
    V2(MisbehaviorObservationsV2),
}

impl MisbehaviorObservations {
    /// Verifies the payload shape against the committee size.
    pub fn verify(&self, committee_size: usize) -> bool {
        match self {
            Self::V1(payload) => payload.verify(committee_size),
            Self::V2(payload) => payload.verify(committee_size),
        }
    }
}

impl VersionedMisbehaviorReport {
    pub fn new_v1(
        authority: AuthorityName,
        generation: u64,
        observations: MisbehaviorObservationsV1,
    ) -> Self {
        Self {
            authority,
            payload: MisbehaviorObservations::V1(observations),
            generation,
            digest: OnceCell::new(),
        }
    }

    pub fn new_v2(
        authority: AuthorityName,
        generation: u64,
        observations: MisbehaviorObservationsV2,
    ) -> Self {
        Self {
            authority,
            payload: MisbehaviorObservations::V2(observations),
            generation,
            digest: OnceCell::new(),
        }
    }

    /// Returns the digest of the misbehavior report, caching it if it has not
    /// been computed yet.
    pub fn digest(&self) -> &MisbehaviorReportDigest {
        self.digest
            .get_or_init(|| MisbehaviorReportDigest::new(default_hash(self)))
    }

    /// Returns the summary of the misbehavior report, defined as the sum of all
    /// metrics for all authorities.
    pub fn summary(&self) -> u64 {
        let summary = match &self.payload {
            MisbehaviorObservations::V1(report) => [
                &report.faulty_blocks_provable,
                &report.faulty_blocks_unprovable,
                &report.missing_proposals,
                &report.equivocations,
            ]
            .into_iter()
            .flatten()
            .fold(0u64, |acc, metric| acc.saturating_add(*metric)),
            MisbehaviorObservations::V2(report) => [
                &report.faulty_blocks_provable,
                &report.faulty_blocks_unprovable,
                &report.missing_proposals,
                &report.equivocations,
                &report.invalid_bundle_parts,
            ]
            .into_iter()
            .flatten()
            .fold(0u64, |acc, metric| acc.saturating_add(*metric)),
        };
        if summary == u64::MAX {
            warn!("MisbehaviorReport summary reached its maximum value.");
        }
        summary
    }
}

/// V1 misbehavior observations: per-authority counts for each tracked
/// misbehavior category (faulty blocks, equivocations, missing proposals).
/// Field order is part of the wire format — BCS serializes named struct
/// fields in declaration order. This first version does not include any
/// type of proof.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MisbehaviorObservationsV1 {
    pub faulty_blocks_provable: Vec<u64>,
    pub faulty_blocks_unprovable: Vec<u64>,
    pub missing_proposals: Vec<u64>,
    /// Per-authority count of rounds in which the authority signed more than
    /// one block header, however many extra headers each round held.
    pub equivocations: Vec<u64>,
}

impl MisbehaviorObservationsV1 {
    pub fn verify(&self, committee_size: usize) -> bool {
        // This version of reports are valid as long as they contain the counts for all
        // authorities. Future versions may contain proofs that need verification.
        // However, since the validity of a proof is deeply coupled with the protocol
        // version and the consensus mechanism being used, we cannot verify it here. In
        // the future, reports should be unwrapped (or translated) to a type verifiable
        // by the starfish crate, which means that the verification logic will probably
        // move out of this crate.
        self.faulty_blocks_provable.len() == committee_size
            && self.faulty_blocks_unprovable.len() == committee_size
            && self.equivocations.len() == committee_size
            && self.missing_proposals.len() == committee_size
    }
}

/// V2 misbehavior observations: the V1 categories plus a dedicated
/// per-authority count of invalid bundle parts (counted under
/// `faulty_blocks_unprovable` in the V1 format). Field order is part of the
/// wire format — BCS serializes named struct fields in declaration order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MisbehaviorObservationsV2 {
    pub faulty_blocks_provable: Vec<u64>,
    pub faulty_blocks_unprovable: Vec<u64>,
    pub missing_proposals: Vec<u64>,
    /// Per-authority count of rounds in which the authority signed more than
    /// one block header, however many extra headers each round held.
    pub equivocations: Vec<u64>,
    pub invalid_bundle_parts: Vec<u64>,
}

impl MisbehaviorObservationsV2 {
    pub fn verify(&self, committee_size: usize) -> bool {
        self.faulty_blocks_provable.len() == committee_size
            && self.faulty_blocks_unprovable.len() == committee_size
            && self.missing_proposals.len() == committee_size
            && self.equivocations.len() == committee_size
            && self.invalid_bundle_parts.len() == committee_size
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VersionedDkgMessage {
    V1(dkg_v1::Message<bls12381::G2Element, bls12381::G2Element>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VersionedDkgConfirmation {
    V1(dkg_v1::Confirmation<bls12381::G2Element>),
}

impl Debug for VersionedDkgMessage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            VersionedDkgMessage::V1(msg) => write!(
                f,
                "DKG V1 Message with sender={}, vss_pk.degree={}, encrypted_shares.len()={}",
                msg.sender,
                msg.vss_pk.degree(),
                msg.encrypted_shares.len(),
            ),
        }
    }
}

impl VersionedDkgMessage {
    pub fn sender(&self) -> u16 {
        match self {
            VersionedDkgMessage::V1(msg) => msg.sender,
        }
    }

    pub fn create(
        dkg_version: u64,
        party: Arc<dkg_v1::Party<bls12381::G2Element, bls12381::G2Element>>,
    ) -> FastCryptoResult<VersionedDkgMessage> {
        assert_eq!(dkg_version, 1, "BUG: invalid DKG version");
        let msg = party.create_message(&mut rand08::thread_rng())?;
        Ok(VersionedDkgMessage::V1(msg))
    }

    pub fn unwrap_v1(self) -> dkg_v1::Message<bls12381::G2Element, bls12381::G2Element> {
        match self {
            VersionedDkgMessage::V1(msg) => msg,
        }
    }

    pub fn is_valid_version(&self, dkg_version: u64) -> bool {
        matches!((self, dkg_version), (VersionedDkgMessage::V1(_), 1))
    }
}

impl VersionedDkgConfirmation {
    pub fn sender(&self) -> u16 {
        match self {
            VersionedDkgConfirmation::V1(msg) => msg.sender,
        }
    }

    pub fn num_of_complaints(&self) -> usize {
        match self {
            VersionedDkgConfirmation::V1(msg) => msg.complaints.len(),
        }
    }

    pub fn unwrap_v1(&self) -> &dkg_v1::Confirmation<bls12381::G2Element> {
        match self {
            VersionedDkgConfirmation::V1(msg) => msg,
        }
    }

    pub fn is_valid_version(&self, dkg_version: u64) -> bool {
        matches!((self, dkg_version), (VersionedDkgConfirmation::V1(_), 1))
    }
}

impl ConsensusTransaction {
    pub fn new_certificate_message(
        authority: &AuthorityName,
        certificate: CertifiedTransaction,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        let tx_digest = certificate.digest();
        tx_digest.hash(&mut hasher);
        authority.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::CertifiedTransaction(Box::new(certificate)),
        }
    }

    pub fn new_checkpoint_signature_message(data: CheckpointSignatureMessage) -> Self {
        let mut hasher = DefaultHasher::new();
        data.summary.auth_sig().signature.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::CheckpointSignature(Box::new(data)),
        }
    }

    pub fn new_end_of_publish(authority: AuthorityName) -> Self {
        let mut hasher = DefaultHasher::new();
        authority.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::EndOfPublish(authority),
        }
    }

    pub fn new_capability_notification_v1(capabilities: AuthorityCapabilitiesV1) -> Self {
        let mut hasher = DefaultHasher::new();
        capabilities.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::CapabilityNotificationV1(capabilities),
        }
    }

    pub fn new_signed_capability_notification_v1(
        signed_capabilities: SignedAuthorityCapabilitiesV1,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        signed_capabilities.data().hash(&mut hasher);
        signed_capabilities.auth_sig().hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::SignedCapabilityNotificationV1(signed_capabilities),
        }
    }

    pub fn new_randomness_dkg_message(
        authority: AuthorityName,
        versioned_message: &VersionedDkgMessage,
    ) -> Self {
        let message =
            bcs::to_bytes(versioned_message).expect("message serialization should not fail");
        let mut hasher = DefaultHasher::new();
        message.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::RandomnessDkgMessage(authority, message),
        }
    }
    pub fn new_randomness_dkg_confirmation(
        authority: AuthorityName,
        versioned_confirmation: &VersionedDkgConfirmation,
    ) -> Self {
        let confirmation =
            bcs::to_bytes(versioned_confirmation).expect("message serialization should not fail");
        let mut hasher = DefaultHasher::new();
        confirmation.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::RandomnessDkgConfirmation(authority, confirmation),
        }
    }

    pub fn new_misbehavior_report(report: VersionedMisbehaviorReport) -> Self {
        let serialized_report =
            bcs::to_bytes(&report).expect("report serialization should not fail");
        let mut hasher = DefaultHasher::new();
        serialized_report.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::MisbehaviorReport(report),
        }
    }

    pub fn new_user_transaction(transaction: TransactionEnvelope) -> Self {
        let mut hasher = DefaultHasher::new();
        let tx_digest = transaction.digest();
        tx_digest.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::UserTransactionV1(Box::new(AttestedTransaction::new(
                transaction,
                None,
            ))),
        }
    }

    pub fn new_overload_notification_v1(
        authority: AuthorityName,
        load_shedding_percentage: u8,
    ) -> Self {
        // Wall-clock millis-since-epoch is used purely as a unique-per-submission
        // disambiguator in the consensus transaction key, mirroring
        // `AuthorityCapabilitiesV1::new`, because `consensus_message_processed`
        // dedups by key for the full epoch.
        // The receive side uses the percentage value directly; the generation is only
        // for key uniqueness, not for ordering (consensus already orders deliveries).
        let generation: u64 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("IOTA did not exist prior to 1970")
            .as_millis()
            .try_into()
            .expect("This build of iota is not supported in the year 500,000,000");
        let mut hasher = DefaultHasher::new();
        authority.hash(&mut hasher);
        generation.hash(&mut hasher);
        load_shedding_percentage.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::OverloadNotificationV1(
                authority,
                generation,
                load_shedding_percentage,
            ),
        }
    }

    pub fn new_transaction_deny_rule_proposal(proposal: TransactionDenyRuleProposal) -> Self {
        let mut hasher = DefaultHasher::new();
        proposal.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::TransactionDenyRuleProposal(proposal),
        }
    }

    pub fn new_transaction_deny_rule_proposal_v2(proposal: TransactionDenyRuleProposalV2) -> Self {
        let mut hasher = DefaultHasher::new();
        proposal.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::TransactionDenyRuleProposalV2(proposal),
        }
    }

    pub fn new_attested_user_transaction(attested_tx: AttestedTransaction) -> Self {
        let mut hasher = DefaultHasher::new();
        attested_tx.digest().hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::UserTransactionV1(Box::new(attested_tx)),
        }
    }

    pub fn get_tracking_id(&self) -> u64 {
        (&self.tracking_id[..])
            .read_u64::<BigEndian>()
            .unwrap_or_default()
    }

    pub fn key(&self) -> ConsensusTransactionKey {
        match &self.kind {
            ConsensusTransactionKind::CertifiedTransaction(cert) => {
                ConsensusTransactionKey::Certificate(*cert.digest())
            }
            ConsensusTransactionKind::CheckpointSignature(data) => {
                ConsensusTransactionKey::CheckpointSignature(
                    data.summary.auth_sig().authority,
                    data.summary.sequence_number,
                )
            }
            ConsensusTransactionKind::EndOfPublish(authority) => {
                ConsensusTransactionKey::EndOfPublish(*authority)
            }
            ConsensusTransactionKind::CapabilityNotificationV1(cap) => {
                ConsensusTransactionKey::CapabilityNotification(cap.authority, cap.generation)
            }
            ConsensusTransactionKind::SignedCapabilityNotificationV1(signed_cap) => {
                ConsensusTransactionKey::CapabilityNotification(
                    signed_cap.authority,
                    signed_cap.generation,
                )
            }

            #[allow(deprecated)]
            ConsensusTransactionKind::NewJWKFetchedDeprecated => {
                ConsensusTransactionKey::NewJWKFetchedDeprecated
            }
            ConsensusTransactionKind::RandomnessDkgMessage(authority, _) => {
                ConsensusTransactionKey::RandomnessDkgMessage(*authority)
            }
            ConsensusTransactionKind::RandomnessDkgConfirmation(authority, _) => {
                ConsensusTransactionKey::RandomnessDkgConfirmation(*authority)
            }
            ConsensusTransactionKind::MisbehaviorReport(report) => {
                ConsensusTransactionKey::MisbehaviorReport(
                    report.authority,
                    *report.digest(),
                    report.generation,
                )
            }
            ConsensusTransactionKind::UserTransactionV1(tx) => {
                ConsensusTransactionKey::UserTransaction(*tx.digest())
            }
            ConsensusTransactionKind::OverloadNotificationV1(authority, generation, _) => {
                ConsensusTransactionKey::OverloadNotificationV1(*authority, *generation)
            }
            ConsensusTransactionKind::TransactionDenyRuleProposal(proposal) => {
                ConsensusTransactionKey::TransactionDenyRuleProposal(
                    proposal.authority,
                    proposal.generation,
                )
            }
            ConsensusTransactionKind::TransactionDenyRuleProposalV2(proposal) => {
                ConsensusTransactionKey::TransactionDenyRuleProposal(
                    proposal.authority,
                    proposal.generation,
                )
            }
        }
    }

    pub fn is_user_certificate(&self) -> bool {
        matches!(self.kind, ConsensusTransactionKind::CertifiedTransaction(_))
    }

    pub fn is_end_of_publish(&self) -> bool {
        matches!(self.kind, ConsensusTransactionKind::EndOfPublish(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pre-refactor wire shape of `VersionedMisbehaviorReport` — only `payload`
    /// crossed the wire (the digest cache was `#[serde(skip)]`). Used to pin
    /// post-refactor bytes against the legacy encoding.
    #[derive(Serialize)]
    struct LegacyVersionedMisbehaviorReport<'a> {
        payload: &'a MisbehaviorObservations,
    }

    fn sample_payload() -> MisbehaviorObservations {
        MisbehaviorObservations::V1(MisbehaviorObservationsV1 {
            faulty_blocks_provable: vec![1, 2, 3],
            faulty_blocks_unprovable: vec![4, 5, 6],
            missing_proposals: vec![7, 8, 9],
            equivocations: vec![10, 11, 12],
        })
    }

    /// Pins the BCS encoding of `VersionedMisbehaviorReport` against the
    /// pre-refactor 3-tuple layout `(AuthorityName, { payload }, u64)`. Testnet
    /// is running the legacy format; if the bytes ever drift, validators on
    /// the new build will reject reports from validators on the old build (or
    /// vice versa) and consensus halts. Reordering struct fields, adding a
    /// non-`skip` field, or renaming a field's serde tag will all trip this
    /// test.
    #[test]
    fn misbehavior_report_wire_format_unchanged() {
        let authority = AuthorityName::default();
        let generation: u64 = 42;
        let payload = sample_payload();

        let legacy_bytes = bcs::to_bytes(&(
            authority,
            LegacyVersionedMisbehaviorReport { payload: &payload },
            generation,
        ))
        .unwrap();

        let new = VersionedMisbehaviorReport {
            authority,
            payload,
            generation,
            digest: OnceCell::new(),
        };
        let new_bytes = bcs::to_bytes(&new).unwrap();

        assert_eq!(
            legacy_bytes, new_bytes,
            "VersionedMisbehaviorReport wire format must not change — testnet is live"
        );
    }

    /// Pins the BCS encoding of the `MisbehaviorObservations::V2` payload:
    /// variant tag 1 (ULEB128 of the declaration index) followed by the five
    /// per-authority vectors in declaration order.
    #[test]
    fn misbehavior_observations_v2_wire_format() {
        let payload = MisbehaviorObservations::V2(MisbehaviorObservationsV2 {
            faulty_blocks_provable: vec![1, 2, 3],
            faulty_blocks_unprovable: vec![4, 5, 6],
            missing_proposals: vec![7, 8, 9],
            equivocations: vec![10, 11, 12],
            invalid_bundle_parts: vec![13, 14, 15],
        });

        let mut expected = vec![1u8];
        expected.extend(
            bcs::to_bytes(&(
                vec![1u64, 2, 3],
                vec![4u64, 5, 6],
                vec![7u64, 8, 9],
                vec![10u64, 11, 12],
                vec![13u64, 14, 15],
            ))
            .unwrap(),
        );

        assert_eq!(
            bcs::to_bytes(&payload).unwrap(),
            expected,
            "MisbehaviorObservations::V2 wire format must not change"
        );
    }

    /// `ConsensusTransactionKind::MisbehaviorReport`'s variant tag is its
    /// position in the enum (BCS encodes enum variants as ULEB128 of the
    /// declaration index). Reordering variants — even if the new wrapping
    /// layout is byte-identical otherwise — would shift the tag and break
    /// every node still on the old build. This test catches that and also
    /// confirms the post-tag bytes equal the legacy 3-tuple encoding.
    #[test]
    fn misbehavior_report_consensus_kind_wire_format_unchanged() {
        let authority = AuthorityName::default();
        let generation: u64 = 7;
        let payload = sample_payload();

        let new_kind = ConsensusTransactionKind::MisbehaviorReport(VersionedMisbehaviorReport {
            authority,
            payload: payload.clone(),
            generation,
            digest: OnceCell::new(),
        });
        let new_bytes = bcs::to_bytes(&new_kind).unwrap();

        // Legacy encoding: variant tag (8 = position of MisbehaviorReport in
        // the enum, ULEB128 single byte) followed by the 3-tuple body.
        let mut legacy_bytes = vec![8u8];
        legacy_bytes.extend(
            bcs::to_bytes(&(
                authority,
                LegacyVersionedMisbehaviorReport { payload: &payload },
                generation,
            ))
            .unwrap(),
        );

        assert_eq!(
            legacy_bytes, new_bytes,
            "ConsensusTransactionKind::MisbehaviorReport wire format must not change — testnet is live"
        );
    }

    /// Pins `ConsensusTransactionKind::TransactionDenyRuleProposal`'s variant
    /// tag (11) and body layout: `(authority, generation, DenyRuleSet)`
    /// with the rule set's fields in declaration order. Reordering enum
    /// variants or `DenyRuleSet` fields breaks nodes on the old build.
    #[test]
    fn deny_rule_proposal_consensus_kind_wire_format_unchanged() {
        use iota_sdk_types::{Address, DenyRuleSet, ObjectId};

        let authority = AuthorityName::default();
        let address = Address::new([7u8; 32]);
        let object = ObjectId::new([8u8; 32]);
        let package = ObjectId::new([9u8; 32]);

        // Six one-hot switch patterns: a single sample can't pin the order of
        // equal-valued booleans, so pin each switch position separately. The
        // deny lists get distinct contents for the same reason.
        for hot in 0..6usize {
            let switch = |i: usize| i == hot;
            let proposal = TransactionDenyRuleProposal {
                authority,
                generation: 42,
                proposed_rules: DenyRuleSet {
                    denied_addresses: [address].into(),
                    denied_objects: [object].into(),
                    denied_packages: [package].into(),
                    package_publish_disabled: switch(0),
                    package_upgrade_disabled: switch(1),
                    shared_object_disabled: switch(2),
                    user_transaction_disabled: switch(3),
                    receiving_objects_disabled: switch(4),
                    move_authenticator_disabled: switch(5),
                },
            };
            let new_bytes = bcs::to_bytes(&ConsensusTransactionKind::TransactionDenyRuleProposal(
                proposal,
            ))
            .unwrap();

            let mut legacy_bytes = vec![11u8];
            legacy_bytes.extend(
                bcs::to_bytes(&(
                    authority,
                    42u64,
                    (
                        vec![address],
                        vec![object],
                        vec![package],
                        switch(0), // package_publish_disabled
                        switch(1), // package_upgrade_disabled
                        switch(2), // shared_object_disabled
                        switch(3), // user_transaction_disabled
                        switch(4), // receiving_objects_disabled
                        switch(5), // move_authenticator_disabled
                    ),
                ))
                .unwrap(),
            );

            assert_eq!(
                legacy_bytes, new_bytes,
                "ConsensusTransactionKind::TransactionDenyRuleProposal wire format must not \
                 change (switch {hot})"
            );
        }
    }

    /// Pins `ConsensusTransactionKind::TransactionDenyRuleProposalV2`'s variant
    /// tag (12) and body layout: `(authority, generation, DenyRuleSetKind)`,
    /// where `DenyRuleSetKind::V2` has tag 0 and the switches are a sorted
    /// sequence of names.
    #[test]
    fn deny_rule_proposal_v2_consensus_kind_wire_format() {
        use iota_sdk_types::{Address, DenyRuleSetV2, ObjectId, deny_switches};

        let authority = AuthorityName::default();
        let address = Address::new([7u8; 32]);
        let object = ObjectId::new([8u8; 32]);
        let package = ObjectId::new([9u8; 32]);
        let proposal = TransactionDenyRuleProposalV2 {
            authority,
            generation: 42,
            proposed_rules: DenyRuleSetV2 {
                denied_addresses: [address].into(),
                denied_objects: [object].into(),
                denied_packages: [package].into(),
                switches: [
                    deny_switches::USER_TRANSACTION_DISABLED.to_owned(),
                    deny_switches::CLAIM_ACCOUNT_DISABLED.to_owned(),
                ]
                .into(),
            }
            .into(),
        };
        let bytes = bcs::to_bytes(&ConsensusTransactionKind::TransactionDenyRuleProposalV2(
            proposal,
        ))
        .unwrap();

        let mut expected = vec![12u8];
        expected.extend(
            bcs::to_bytes(&(
                authority,
                42u64,
                0u8,
                (
                    vec![address],
                    vec![object],
                    vec![package],
                    vec!["claim_account_disabled", "user_transaction_disabled"],
                ),
            ))
            .unwrap(),
        );
        assert_eq!(expected, bytes);
    }

    /// A first-version proposal becomes a second-version one naming its
    /// switches.
    #[test]
    fn deny_rule_proposal_converts_to_v2() {
        use iota_sdk_types::{DenyRuleSet, deny_switches};

        let v1 = TransactionDenyRuleProposal {
            authority: AuthorityName::default(),
            generation: 42,
            proposed_rules: DenyRuleSet {
                user_transaction_disabled: true,
                ..Default::default()
            },
        };
        let v2 = TransactionDenyRuleProposalV2::from(v1);
        assert_eq!(v2.generation, 42);
        assert_eq!(
            *v2.proposed_rules.switches(),
            [deny_switches::USER_TRANSACTION_DISABLED.to_owned()].into()
        );
    }

    /// The proposal round-trips through BCS unchanged.
    #[test]
    fn deny_rule_proposal_bcs_round_trip() {
        use iota_sdk_types::{Address, DenyRuleSet, ObjectId};

        let proposal = TransactionDenyRuleProposal {
            authority: AuthorityName::default(),
            generation: 42,
            proposed_rules: DenyRuleSet {
                denied_addresses: [Address::new([1u8; 32])].into(),
                denied_objects: [ObjectId::new([2u8; 32])].into(),
                denied_packages: [ObjectId::new([3u8; 32])].into(),
                package_publish_disabled: true,
                shared_object_disabled: true,
                receiving_objects_disabled: true,
                ..Default::default()
            },
        };
        let bytes = bcs::to_bytes(&proposal).unwrap();
        assert_eq!(proposal, bcs::from_bytes(&bytes).unwrap());
    }

    /// The generation is wall-clock time, but never regresses below a
    /// recorded proposal's generation even if the clock stepped backward.
    #[test]
    fn proposal_generation_supersedes_last_generation() {
        use iota_sdk_types::DenyRuleSet;

        let authority = AuthorityName::default();
        let fresh = TransactionDenyRuleProposal::new(authority, DenyRuleSet::default(), None);
        assert!(fresh.generation > 0);

        let far_future = fresh.generation + 1_000_000_000;
        let successor =
            TransactionDenyRuleProposal::new(authority, DenyRuleSet::default(), Some(far_future));
        assert_eq!(successor.generation, far_future + 1);
    }
}
