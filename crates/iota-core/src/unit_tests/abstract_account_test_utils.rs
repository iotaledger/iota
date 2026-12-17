// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! A single-authority environment for abstract-account tests.
//!
//! Publishes the same Move package the end-to-end abstract-account tests use,
//! creates a shared account guarded by its ed25519 authenticator, and funds the
//! account so it can pay for its own transactions. The attestation and
//! consensus-submission extensions live in `attestation_test_utils`.

use std::{path::PathBuf, sync::Arc};

use fastcrypto::encoding::{Encoding, Hex};
use iota_config::node::AuthorityOverloadConfig;
use iota_move_build::BuildConfig;
use iota_sdk_crypto::{Signer, ed25519::Ed25519PrivateKey};
use iota_sdk_types::{
    Address, Argument, Ed25519Signature, Identifier, MoveAuthenticator, MoveAuthenticatorV1,
    ObjectId, ObjectReference, Owner, ProgrammableTransaction, SharedObjectReference, StructTag,
    Transaction, TransactionDigest, TransactionEffects, TransactionExpiration, TypeTag,
    UserSignature,
};
use iota_types::{
    IOTA_FRAMEWORK_PACKAGE_ID,
    crypto::{AccountPrivateKey, get_key_pair},
    effects::TransactionEffectsAPI,
    move_package,
    object::Object,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{CallArg, TEST_ONLY_GAS_UNIT_FOR_PUBLISH, TransactionAPI, TransactionEnvelope},
    utils::{to_sender_signed_transaction, to_sender_signed_transaction_with_optional_sponsor},
};

use crate::authority::{
    AuthorityState, authority_test_utils::send_and_confirm_transaction,
    move_integration_tests::created_package_ref, test_authority_builder::TestAuthorityBuilder,
};

/// The abstract-account package shared with the end-to-end tests, relative to
/// this crate's manifest directory.
const AA_PACKAGE_PATH: &[&str] = &[
    "..",
    "iota-e2e-tests",
    "tests",
    "abstract_account",
    "abstract_account",
];
/// A package that depends on the account package and holds an authenticator
/// that reads the transaction nonce, relative to this crate's manifest
/// directory. It is published bundled with the account package.
const AA_TX_NONCE_PACKAGE_PATH: &[&str] = &[
    "..",
    "iota-e2e-tests",
    "tests",
    "abstract_account",
    "abstract_account_tx_nonce",
];
/// A package that depends on the account package and holds an authenticator
/// that loops after a signature that checks, relative to this crate's manifest
/// directory. It is published bundled with the account package.
const AA_LOOP_PACKAGE_PATH: &[&str] = &[
    "..",
    "iota-e2e-tests",
    "tests",
    "abstract_account",
    "abstract_account_loop",
];
/// The module holding `AbstractAccount` and its field accessors.
const AA_MODULE: &str = "abstract_account";
const AA_ACCOUNT_TYPE: &str = "AbstractAccount";
/// The module holding `create`, `rotate_public_key` and the authenticators.
const AA_KEYED_MODULE: &str = "abstract_account_keyed";
const AA_AUTHENTICATE_ED25519: &str = "authenticate_ed25519";
pub const AA_AUTHENTICATE_ED25519_VIA_SIGNING_DIGEST: &str =
    "authenticate_ed25519_via_signing_digest";
/// The module of `AA_TX_NONCE_PACKAGE_PATH` holding
/// `AA_AUTHENTICATE_ED25519_READING_TX_NONCE`.
pub const AA_TX_NONCE_MODULE: &str = "abstract_account_tx_nonce";
pub const AA_AUTHENTICATE_ED25519_READING_TX_NONCE: &str = "authenticate_ed25519_reading_tx_nonce";
/// The module of `AA_LOOP_PACKAGE_PATH` holding
/// `AA_AUTHENTICATE_ED25519_THEN_LOOP`.
pub const AA_LOOP_MODULE: &str = "abstract_account_loop";
pub const AA_AUTHENTICATE_ED25519_THEN_LOOP: &str = "authenticate_ed25519_then_loop";
/// The funder's coin that the setup leaves untouched, so a sponsored
/// transaction can pay with it.
const SPONSOR_GAS_INDEX: usize = 7;

pub struct AbstractAccountTestEnv {
    pub authority: Arc<AuthorityState>,
    funder: Address,
    funder_key: AccountPrivateKey,
    gas_ids: Vec<ObjectId>,
    /// The path of the published package, relative to this crate's manifest
    /// directory.
    package_path: &'static [&'static str],
    package_id: ObjectId,
    metadata_ref: ObjectReference,
    account: SharedObjectReference,
    account_address: Address,
    /// Coins owned by the account. Each of its transactions takes a fresh one,
    /// so two transactions built before either executes never contend for the
    /// same owned object.
    account_gas_ids: Vec<ObjectId>,
    next_account_gas: usize,
    /// The key matching the public key the account currently stores.
    owner_key: Ed25519PrivateKey,
    /// Bumped so each account transaction writes a distinct dynamic field.
    next_field_key: u8,
}

impl AbstractAccountTestEnv {
    /// Publishes the account package, creates a shared account authenticated by
    /// a fresh ed25519 key, and funds it.
    pub async fn new() -> Self {
        Self::new_with_overload_config(AuthorityOverloadConfig::default()).await
    }

    /// Like [`Self::new()`], for a validator that uses `overload_config`.
    pub async fn new_with_overload_config(overload_config: AuthorityOverloadConfig) -> Self {
        let (funder, funder_key): (_, AccountPrivateKey) = get_key_pair();
        let (_, owner_key): (_, AccountPrivateKey) = get_key_pair();
        let gas_ids = (0..8).map(|_| ObjectId::random()).collect();

        Self::new_with(
            funder,
            funder_key,
            owner_key,
            gas_ids,
            overload_config,
            AA_PACKAGE_PATH,
        )
        .await
    }

    /// Like [`Self::new()`], with the account package published bundled with
    /// the package of `AA_AUTHENTICATE_ED25519_READING_TX_NONCE`, in
    /// `AA_TX_NONCE_MODULE`.
    pub async fn new_with_tx_nonce_authenticator() -> Self {
        let (funder, funder_key): (_, AccountPrivateKey) = get_key_pair();
        let (_, owner_key): (_, AccountPrivateKey) = get_key_pair();
        let gas_ids = (0..8).map(|_| ObjectId::random()).collect();

        Self::new_with(
            funder,
            funder_key,
            owner_key,
            gas_ids,
            AuthorityOverloadConfig::default(),
            AA_TX_NONCE_PACKAGE_PATH,
        )
        .await
    }

    /// Two environments built from the same keys and objects through the same
    /// transactions, so they hold the same state, and a transaction built on
    /// one executes alike on the other: one stands in for a validator, the
    /// other for a node executing from a checkpoint.
    pub async fn new_pair() -> (Self, Self) {
        Self::new_pair_with(AA_PACKAGE_PATH).await
    }

    /// Like [`Self::new_pair()`], with the account package published bundled
    /// with the package of `AA_AUTHENTICATE_ED25519_THEN_LOOP`, in
    /// `AA_LOOP_MODULE`.
    pub async fn new_pair_with_loop_authenticator() -> (Self, Self) {
        Self::new_pair_with(AA_LOOP_PACKAGE_PATH).await
    }

    async fn new_pair_with(package_path: &'static [&'static str]) -> (Self, Self) {
        let (funder, funder_key): (_, AccountPrivateKey) = get_key_pair();
        let (_, owner_key): (_, AccountPrivateKey) = get_key_pair();
        let gas_ids: Vec<ObjectId> = (0..8).map(|_| ObjectId::random()).collect();
        let first = Self::new_with(
            funder,
            funder_key.clone(),
            owner_key.clone(),
            gas_ids.clone(),
            AuthorityOverloadConfig::default(),
            package_path,
        )
        .await;
        let second = Self::new_with(
            funder,
            funder_key,
            owner_key,
            gas_ids,
            AuthorityOverloadConfig::default(),
            package_path,
        )
        .await;

        (first, second)
    }

    async fn new_with(
        funder: Address,
        funder_key: AccountPrivateKey,
        owner_key: Ed25519PrivateKey,
        gas_ids: Vec<ObjectId>,
        overload_config: AuthorityOverloadConfig,
        package_path: &'static [&'static str],
    ) -> Self {
        let objects: Vec<Object> = gas_ids
            .iter()
            .map(|id| Object::with_id_owner_for_testing(*id, funder))
            .collect();
        let authority = TestAuthorityBuilder::new()
            .with_starting_objects(&objects)
            .with_authority_overload_config(overload_config)
            .build()
            .await;

        let mut env = Self {
            authority,
            funder,
            funder_key,
            gas_ids,
            package_path,
            package_id: ObjectId::ZERO,
            metadata_ref: ObjectReference::new(ObjectId::ZERO, 1.into(), Default::default()),
            account: SharedObjectReference {
                object_id: ObjectId::ZERO,
                initial_shared_version: 1.into(),
                mutable: false,
            },
            account_address: Address::ZERO,
            account_gas_ids: Vec::new(),
            next_account_gas: 0,
            owner_key,
            next_field_key: 0,
        };
        env.publish_package().await;
        env.create_account().await;
        env.fund_account().await;
        env
    }

    /// The account object at its current version.
    pub fn account_ref(&self) -> ObjectReference {
        self.object(&self.account.object_id).object_ref()
    }

    /// The key account that published the package and funded the account. It
    /// is the sponsor of a sponsored account transaction.
    pub fn funder(&self) -> Address {
        self.funder
    }

    /// The object with `id` as the authority holds it now; panics when it is not
    /// live.
    pub fn object(&self, id: &ObjectId) -> Object {
        self.authority
            .get_object(id)
            .unwrap_or_else(|| panic!("{id} must be live"))
    }

    pub(crate) fn rgp(&self) -> u64 {
        self.authority.reference_gas_price_for_testing().unwrap()
    }

    pub(crate) fn budget(&self) -> u64 {
        self.rgp() * TEST_ONLY_GAS_UNIT_FOR_PUBLISH * 10
    }

    fn gas_ref(&self, index: usize) -> ObjectReference {
        self.authority
            .get_object(&self.gas_ids[index])
            .unwrap()
            .object_ref()
    }

    fn account_type(&self) -> TypeTag {
        format!("{}::{AA_MODULE}::{AA_ACCOUNT_TYPE}", self.package_id)
            .parse()
            .unwrap()
    }

    async fn publish_package(&mut self) {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.extend(self.package_path);
        let compiled_package = BuildConfig::new_for_testing().build(&path).unwrap();
        // With the account package when `package_path` depends on it.
        let modules = compiled_package.get_package_bytes(true);
        let dependencies = compiled_package.get_dependency_storage_package_ids();

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.publish_immutable(modules, dependencies);
            builder.finish()
        };
        let effects = self.execute_as_funder(pt, 0).await;
        assert!(
            effects.status().is_success(),
            "publishing the account package must succeed, got {:?}",
            effects.status()
        );

        self.package_id = created_package_ref(&effects).object_id;
        let metadata_id = move_package::derive_package_metadata_id(self.package_id);
        self.metadata_ref = self
            .authority
            .get_object(&metadata_id)
            .expect("the package carries authenticator metadata")
            .object_ref();
    }

    /// Builds an `AuthenticatorFunctionRefV1` for the ed25519 authenticator and
    /// appends it to the arguments of a call on the account package.
    fn call_with_auth_function_ref(
        &self,
        builder: &mut ProgrammableTransactionBuilder,
        target_function: &str,
        authenticate_function: &str,
        leading_arguments: Vec<Argument>,
    ) {
        self.call_with_auth_function_ref_in(
            builder,
            target_function,
            AA_KEYED_MODULE,
            authenticate_function,
            leading_arguments,
        );
    }

    /// Like [`Self::call_with_auth_function_ref()`], for an authenticator in
    /// `authenticate_module` of the published package.
    fn call_with_auth_function_ref_in(
        &self,
        builder: &mut ProgrammableTransactionBuilder,
        target_function: &str,
        authenticate_module: &str,
        authenticate_function: &str,
        mut leading_arguments: Vec<Argument>,
    ) {
        let arguments = vec![
            builder
                .obj(CallArg::ImmutableOrOwned(self.metadata_ref))
                .unwrap(),
            builder.pure(authenticate_module).unwrap(),
            builder.pure(authenticate_function).unwrap(),
        ];
        let auth_fn_ref = builder.programmable_move_call(
            IOTA_FRAMEWORK_PACKAGE_ID,
            Identifier::from_static("authenticator_function"),
            Identifier::from_static("create_auth_function_ref_v1"),
            vec![self.account_type()],
            arguments,
        );
        leading_arguments.push(auth_fn_ref);
        builder.programmable_move_call(
            self.package_id,
            Identifier::from_static(AA_KEYED_MODULE),
            Identifier::new(target_function).unwrap(),
            vec![],
            leading_arguments,
        );
    }

    async fn create_account(&mut self) {
        let public_key = self.owner_key.public_key().bytes().to_vec();
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let public_key = builder.pure(public_key).unwrap();
            self.call_with_auth_function_ref(
                &mut builder,
                "create",
                AA_AUTHENTICATE_ED25519,
                vec![public_key],
            );
            builder.finish()
        };
        let effects = self.execute_as_funder(pt, 1).await;
        assert!(
            effects.status().is_success(),
            "creating the account must succeed, got {:?}",
            effects.status()
        );

        let account_ref = *effects
            .created()
            .into_iter()
            .find(|created| matches!(created.owner(), Owner::Shared { .. }))
            .expect("account creation must share an object")
            .reference();
        self.account = SharedObjectReference {
            object_id: account_ref.object_id,
            initial_shared_version: account_ref.version,
            mutable: false,
        };
        self.account_address = account_ref.object_id.into();
    }

    /// The account pays for its own transactions, so it needs coins of its own.
    async fn fund_account(&mut self) {
        for index in [2, 4, 5, 6] {
            let tx_data = Transaction::new_transfer(
                self.account_address,
                self.gas_ref(index),
                self.funder,
                self.gas_ref(3),
                self.budget(),
                self.rgp(),
            );
            let effects = self
                .confirm(to_sender_signed_transaction(tx_data, &self.funder_key))
                .await;
            assert!(
                effects.status().is_success(),
                "funding the account must succeed, got {:?}",
                effects.status()
            );
            self.account_gas_ids.push(self.gas_ids[index]);
        }
    }

    /// Takes the next unused coin owned by the account.
    fn take_account_gas(&mut self) -> ObjectReference {
        let id = *self
            .account_gas_ids
            .get(self.next_account_gas)
            .expect("the account ran out of gas coins; fund it with more");
        self.next_account_gas += 1;
        self.authority.get_object(&id).unwrap().object_ref()
    }

    /// Runs a setup transaction that touches only owned objects, where
    /// consensus is not involved.
    async fn execute_as_funder(
        &self,
        pt: ProgrammableTransaction,
        gas_index: usize,
    ) -> TransactionEffects {
        let tx_data = Transaction::new_programmable(
            self.funder,
            vec![self.gas_ref(gas_index)],
            pt,
            self.budget(),
            self.rgp(),
        );
        self.confirm(to_sender_signed_transaction(tx_data, &self.funder_key))
            .await
    }

    async fn confirm(&self, tx: TransactionEnvelope) -> TransactionEffects {
        send_and_confirm_transaction(&self.authority, tx)
            .await
            .unwrap()
            .1
            .into_data()
    }

    /// A transaction sent by the account, authenticated with the key currently
    /// in force, so it passes against the account's present state.
    pub fn account_transaction(&mut self) -> TransactionEnvelope {
        let owner_key = self.owner_key.clone();
        self.account_transaction_signed_with(&owner_key)
    }

    /// A transaction sent by the account that writes a fresh dynamic field, so
    /// the body always succeeds and only authentication decides the outcome.
    /// It is authenticated with `signing_key`, which only satisfies the
    /// authenticator while the account still stores the matching public key.
    pub fn account_transaction_signed_with(
        &mut self,
        signing_key: &Ed25519PrivateKey,
    ) -> TransactionEnvelope {
        let pt = self.add_field_transaction();

        self.sign_with_move_authenticator(pt, signing_key)
    }

    /// Like [`Self::account_transaction()`], with a gas budget of `budget`.
    pub fn account_transaction_with_budget(&mut self, budget: u64) -> TransactionEnvelope {
        let pt = self.add_field_transaction();
        let gas = self.take_account_gas();
        let tx_data =
            Transaction::new_programmable(self.account_address, vec![gas], pt, budget, self.rgp());
        let authenticator = self.move_authenticator(&tx_data, &self.owner_key);

        TransactionEnvelope::from_user_sig_data(tx_data, vec![authenticator])
    }

    /// Two transactions sent by the account that pay with the same coin, so at
    /// most one of them can execute.
    pub fn account_transactions_on_one_coin(
        &mut self,
    ) -> (TransactionEnvelope, TransactionEnvelope) {
        let gas = self.take_account_gas();
        let owner_key = self.owner_key.clone();
        let first = self.add_field_transaction();
        let first = self.sign_with_move_authenticator_paying_with(first, &owner_key, gas);
        let second = self.add_field_transaction();
        let second = self.sign_with_move_authenticator_paying_with(second, &owner_key, gas);

        (first, second)
    }

    /// Like [`Self::account_transaction()`], but sponsored by the funder: see
    /// [`Self::sponsored_account_transaction_signed_with()`].
    pub fn sponsored_account_transaction(&mut self) -> TransactionEnvelope {
        let owner_key = self.owner_key.clone();
        self.sponsored_account_transaction_signed_with(&owner_key)
    }

    /// Like [`Self::account_transaction_signed_with()`], but sponsored by the
    /// funder, which signs with its key and pays with a coin of its own: the
    /// gas owner authorized the transaction whatever the account's
    /// authenticator says.
    pub fn sponsored_account_transaction_signed_with(
        &mut self,
        signing_key: &Ed25519PrivateKey,
    ) -> TransactionEnvelope {
        let pt = self.add_field_transaction();
        let tx_data = Transaction::new_programmable_allow_sponsor(
            self.account_address,
            vec![self.gas_ref(SPONSOR_GAS_INDEX)],
            pt,
            self.budget(),
            self.rgp(),
            self.funder,
        );
        let authenticator = self.move_authenticator(&tx_data, signing_key);

        to_sender_signed_transaction_with_optional_sponsor(
            tx_data,
            authenticator,
            Some(&self.funder_key),
        )
    }

    /// A transaction from the funder that fails at execution: it transfers
    /// more than its gas coin holds. Signed, not executed.
    pub fn failing_funder_transaction(&self) -> TransactionEnvelope {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_iota(self.funder, Some(u64::MAX));
        let tx_data = Transaction::new_programmable(
            self.funder,
            vec![self.gas_ref(0)],
            builder.finish(),
            self.budget(),
            self.rgp(),
        );

        to_sender_signed_transaction(tx_data, &self.funder_key)
    }

    /// Like [`Self::account_transaction()`], with a transaction dependency
    /// input naming `dependency`.
    pub fn dependent_account_transaction(
        &mut self,
        dependency: TransactionDigest,
    ) -> TransactionEnvelope {
        let owner_key = self.owner_key.clone();
        self.dependent_account_transaction_signed_with(dependency, &owner_key)
    }

    /// Like [`Self::account_transaction_signed_with()`], with a transaction
    /// dependency input naming `dependency` and the epoch expiration it
    /// requires.
    pub fn dependent_account_transaction_signed_with(
        &mut self,
        dependency: TransactionDigest,
        signing_key: &Ed25519PrivateKey,
    ) -> TransactionEnvelope {
        let mut pt = self.add_field_transaction();
        pt.inputs.push(CallArg::TransactionDependency(dependency));
        let gas = self.take_account_gas();
        let mut tx_data = Transaction::new_programmable(
            self.account_address,
            vec![gas],
            pt,
            self.budget(),
            self.rgp(),
        );
        if let Transaction::V1(v1) = &mut tx_data {
            v1.expiration =
                TransactionExpiration::Epoch(self.authority.epoch_store_for_testing().epoch());
        }
        let authenticator = self.move_authenticator(&tx_data, signing_key);

        TransactionEnvelope::from_user_sig_data(tx_data, vec![authenticator])
    }

    /// Like [`Self::account_transaction()`], with the randomness state as one
    /// more input, taken immutably and used by no command, so the transaction
    /// uses `Random`.
    pub fn account_transaction_using_randomness(&mut self) -> TransactionEnvelope {
        let mut pt = self.add_field_transaction();
        let randomness_state = self.object(&ObjectId::RANDOMNESS_STATE);
        let Owner::Shared(initial_shared_version) = randomness_state.owner else {
            panic!("the randomness state must be a shared object");
        };
        pt.inputs.push(CallArg::Shared(SharedObjectReference::new(
            ObjectId::RANDOMNESS_STATE,
            initial_shared_version,
            false,
        )));
        let owner_key = self.owner_key.clone();

        self.sign_with_move_authenticator(pt, &owner_key)
    }

    /// The body of an account transaction: it writes a fresh dynamic field, so
    /// it always succeeds.
    fn add_field_transaction(&mut self) -> ProgrammableTransaction {
        let field_key = self.next_field_key;
        self.next_field_key += 1;
        let mut builder = ProgrammableTransactionBuilder::new();
        let account = builder
            .obj(CallArg::Shared(SharedObjectReference {
                mutable: true,
                ..self.account
            }))
            .unwrap();
        let name = builder.pure(field_key).unwrap();
        let value = builder.pure(field_key).unwrap();
        builder.programmable_move_call(
            self.package_id,
            Identifier::from_static(AA_MODULE),
            Identifier::from_static("add_field"),
            vec![TypeTag::U8, TypeTag::U8],
            vec![account, name, value],
        );

        builder.finish()
    }

    fn sign_with_move_authenticator(
        &mut self,
        pt: ProgrammableTransaction,
        signing_key: &Ed25519PrivateKey,
    ) -> TransactionEnvelope {
        let gas = self.take_account_gas();

        self.sign_with_move_authenticator_paying_with(pt, signing_key, gas)
    }

    /// Like [`Self::sign_with_move_authenticator()`], but pays with `gas`.
    fn sign_with_move_authenticator_paying_with(
        &self,
        pt: ProgrammableTransaction,
        signing_key: &Ed25519PrivateKey,
        gas: ObjectReference,
    ) -> TransactionEnvelope {
        let tx_data = Transaction::new_programmable(
            self.account_address,
            vec![gas],
            pt,
            self.budget(),
            self.rgp(),
        );
        let authenticator = self.move_authenticator(&tx_data, signing_key);

        TransactionEnvelope::from_user_sig_data(tx_data, vec![authenticator])
    }

    /// The account's signature on `tx_data`: the authenticator verifies a
    /// hex-encoded raw ed25519 signature over the transaction digest.
    fn move_authenticator(
        &self,
        tx_data: &Transaction,
        signing_key: &Ed25519PrivateKey,
    ) -> UserSignature {
        let signature: Ed25519Signature = signing_key.sign(tx_data.digest().bytes());
        let signature_arg = CallArg::Pure(bcs::to_bytes(&Hex::encode(signature.bytes())).unwrap());

        UserSignature::MoveAuthenticator(MoveAuthenticator::V1(MoveAuthenticatorV1::new(
            vec![signature_arg],
            vec![],
            self.account,
        )))
    }

    /// Rotates the account's public key, which supersedes the account's version
    /// and invalidates every signature made with the previous key. Returns the
    /// key that was replaced.
    pub async fn rotate_owner_key(&mut self) -> Ed25519PrivateKey {
        let (_, new_key): (_, AccountPrivateKey) = get_key_pair();
        let tx = self.rotate_owner_key_transaction(&new_key);
        let effects = self.submit(tx, None).await;
        assert!(
            effects.status().is_success(),
            "rotating the owner key must succeed, got {:?}",
            effects.status()
        );

        std::mem::replace(&mut self.owner_key, new_key)
    }

    /// The transaction of [`Self::rotate_owner_key()`] for `new_key`, signed
    /// with the key in force, for the caller to submit. The key this
    /// environment signs with stays as it is.
    pub fn rotate_owner_key_transaction(
        &mut self,
        new_key: &Ed25519PrivateKey,
    ) -> TransactionEnvelope {
        let new_public_key = new_key.public_key().bytes().to_vec();
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let account = builder
                .obj(CallArg::Shared(SharedObjectReference {
                    mutable: true,
                    ..self.account
                }))
                .unwrap();
            let public_key = builder.pure(new_public_key).unwrap();
            self.call_with_auth_function_ref(
                &mut builder,
                "rotate_public_key",
                AA_AUTHENTICATE_ED25519,
                vec![account, public_key],
            );
            builder.finish()
        };
        // Signed with the key still in force, so the rotation authenticates.
        let current_key = self.owner_key.clone();

        self.sign_with_move_authenticator(pt, &current_key)
    }

    /// A transaction from the account that deletes it, signed with the current
    /// key: `delete_account` accepts only the account as sender.
    pub fn delete_account_transaction(&mut self) -> TransactionEnvelope {
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let account = builder
                .obj(CallArg::Shared(SharedObjectReference {
                    mutable: true,
                    ..self.account
                }))
                .unwrap();
            builder.programmable_move_call(
                self.package_id,
                Identifier::from_static(AA_MODULE),
                Identifier::from_static("delete_account"),
                vec![],
                vec![account],
            );
            builder.finish()
        };
        let current_key = self.owner_key.clone();

        self.sign_with_move_authenticator(pt, &current_key)
    }

    /// Rotates the account's authenticator to `authenticate_function`, keeping
    /// the current public key, so a transaction that authenticated under the
    /// previous authenticator no longer does.
    pub async fn rotate_authenticator_function(&mut self, authenticate_function: &str) {
        self.rotate_authenticator_function_in(AA_KEYED_MODULE, authenticate_function)
            .await;
    }

    /// Like [`Self::rotate_authenticator_function()`], for an authenticator in
    /// `authenticate_module` of the published package.
    pub async fn rotate_authenticator_function_in(
        &mut self,
        authenticate_module: &str,
        authenticate_function: &str,
    ) {
        let tx = self
            .rotate_authenticator_function_transaction(authenticate_module, authenticate_function);
        let effects = self.submit(tx, None).await;
        assert!(
            effects.status().is_success(),
            "rotating the authenticator function must succeed, got {:?}",
            effects.status()
        );
    }

    /// The transaction of [`Self::rotate_authenticator_function_in()`],
    /// unsubmitted, so it can execute alike on both environments of
    /// [`Self::new_pair()`].
    pub fn rotate_authenticator_function_transaction(
        &mut self,
        authenticate_module: &str,
        authenticate_function: &str,
    ) -> TransactionEnvelope {
        let public_key = self.owner_key.public_key().bytes().to_vec();
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let account = builder
                .obj(CallArg::Shared(SharedObjectReference {
                    mutable: true,
                    ..self.account
                }))
                .unwrap();
            let public_key = builder.pure(public_key).unwrap();
            self.call_with_auth_function_ref_in(
                &mut builder,
                "rotate_public_key",
                authenticate_module,
                authenticate_function,
                vec![account, public_key],
            );
            builder.finish()
        };
        let current_key = self.owner_key.clone();

        self.sign_with_move_authenticator(pt, &current_key)
    }

    /// Freezes one of the account's coins, paying with another, and returns
    /// the coin's reference from before the freeze, when the account owned it,
    /// and from after, when it is immutable.
    pub async fn freeze_account_coin(&mut self) -> (ObjectReference, ObjectReference) {
        let coin = self.take_account_gas();
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            let coin_arg = builder.obj(CallArg::ImmutableOrOwned(coin)).unwrap();
            builder.programmable_move_call(
                IOTA_FRAMEWORK_PACKAGE_ID,
                Identifier::from_static("transfer"),
                Identifier::from_static("public_freeze_object"),
                vec![StructTag::new_gas_coin().into()],
                vec![coin_arg],
            );

            builder.finish()
        };
        let current_key = self.owner_key.clone();
        let tx = self.sign_with_move_authenticator(pt, &current_key);
        let effects = self.submit(tx, None).await;
        assert!(
            effects.status().is_success(),
            "freezing the coin must succeed, got {:?}",
            effects.status()
        );
        let frozen = self
            .authority
            .get_object(&coin.object_id)
            .unwrap()
            .object_ref();

        (coin, frozen)
    }

    /// A transaction sent by the account that pays with `gas`, and whose
    /// authenticator takes `authenticator_input` as one more argument after the
    /// signature.
    pub fn account_transaction_with_authenticator_input(
        &mut self,
        gas: ObjectReference,
        authenticator_input: ObjectReference,
    ) -> TransactionEnvelope {
        let pt = self.add_field_transaction();
        let tx_data = Transaction::new_programmable(
            self.account_address,
            vec![gas],
            pt,
            self.budget(),
            self.rgp(),
        );
        let signature: Ed25519Signature = self.owner_key.sign(tx_data.digest().bytes());
        let signature_arg = CallArg::Pure(bcs::to_bytes(&Hex::encode(signature.bytes())).unwrap());
        let authenticator =
            UserSignature::MoveAuthenticator(MoveAuthenticator::V1(MoveAuthenticatorV1::new(
                vec![
                    signature_arg,
                    CallArg::ImmutableOrOwned(authenticator_input),
                ],
                vec![],
                self.account,
            )));

        TransactionEnvelope::from_user_sig_data(tx_data, vec![authenticator])
    }
}
