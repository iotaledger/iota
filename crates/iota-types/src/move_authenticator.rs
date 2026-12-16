// Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeSet, HashSet};

use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, MoveAuthenticator, MoveAuthenticatorV1, ObjectDigest, ObjectId, ObjectReference,
    SharedObjectReference, SigningDigest, TypeTag, Version, crypto::IntentMessage,
};
use serde::Serialize;

use crate::{
    error::{IotaError, IotaResult, UserInputError, UserInputResult},
    signature::{AuthenticatorTrait, VerifyParams},
    transaction::{CallArg, CallArgExt, InputObjectKind, add_type_tag_packages},
};

mod move_authenticator_ext {
    pub trait Sealed {}
    impl Sealed for super::MoveAuthenticator {}
    impl Sealed for super::MoveAuthenticatorV1 {}
}

pub trait MoveAuthenticatorExt: Sized + move_authenticator_ext::Sealed {
    /// Returns the address of the object being authenticated, which acts as the
    /// sender of the transaction.
    fn address(&self) -> Address;

    /// Returns the input objects or primitive values passed to the authenticate
    /// function.
    fn call_args(&self) -> &[CallArg];

    /// Returns the type arguments for the Move authenticate function.
    fn type_args(&self) -> &[TypeTag];

    /// Returns the object that is being authenticated (the account/sender).
    fn object_to_authenticate(&self) -> &CallArg;

    fn object_to_authenticate_components(
        &self,
    ) -> UserInputResult<(ObjectId, Option<Version>, Option<ObjectDigest>)>;

    /// Returns the objects passed to the authenticate function, including the
    /// object to authenticate, followed, if `include_type_arg_packages` is
    /// set, by the packages named by the type arguments.
    fn input_objects(&self, include_type_arg_packages: bool) -> Vec<InputObjectKind>;

    /// Returns the packages that define the types named by the type
    /// arguments, including the types nested in them.
    fn type_arg_packages(&self) -> BTreeSet<ObjectId>;

    fn receiving_objects(&self) -> Vec<ObjectReference>;

    fn shared_objects(&self) -> Vec<SharedObjectReference>;

    fn validity_check(&self, config: &ProtocolConfig) -> UserInputResult;
}

impl MoveAuthenticatorExt for MoveAuthenticator {
    fn address(&self) -> Address {
        match self {
            Self::V1(v1) => v1.address(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn call_args(&self) -> &[CallArg] {
        match self {
            Self::V1(v1) => v1.call_args(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn type_args(&self) -> &[TypeTag] {
        match self {
            Self::V1(v1) => v1.type_args(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn object_to_authenticate(&self) -> &CallArg {
        match self {
            Self::V1(v1) => v1.object_to_authenticate(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn object_to_authenticate_components(
        &self,
    ) -> UserInputResult<(ObjectId, Option<Version>, Option<ObjectDigest>)> {
        match self {
            Self::V1(v1) => v1.object_to_authenticate_components(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn input_objects(&self, include_type_arg_packages: bool) -> Vec<InputObjectKind> {
        match self {
            Self::V1(v1) => v1.input_objects(include_type_arg_packages),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn type_arg_packages(&self) -> BTreeSet<ObjectId> {
        match self {
            Self::V1(v1) => v1.type_arg_packages(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn receiving_objects(&self) -> Vec<ObjectReference> {
        match self {
            Self::V1(v1) => v1.receiving_objects(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn shared_objects(&self) -> Vec<SharedObjectReference> {
        match self {
            Self::V1(v1) => v1.shared_objects(),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn validity_check(&self, config: &ProtocolConfig) -> UserInputResult {
        match self {
            Self::V1(v1) => v1.validity_check(config),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }
}

impl MoveAuthenticatorExt for MoveAuthenticatorV1 {
    // Forward to the inherent accessors of the same name; inherent methods take
    // priority in resolution, so these are not recursive.
    fn address(&self) -> Address {
        self.address()
    }

    fn call_args(&self) -> &[CallArg] {
        self.call_args()
    }

    fn type_args(&self) -> &[TypeTag] {
        self.type_args()
    }

    fn object_to_authenticate(&self) -> &CallArg {
        self.object_to_authenticate()
    }

    fn object_to_authenticate_components(
        &self,
    ) -> UserInputResult<(ObjectId, Option<Version>, Option<ObjectDigest>)> {
        Ok(match self.object_to_authenticate() {
            CallArg::Pure(_) => {
                return Err(UserInputError::Unsupported(
                    "MoveAuthenticatorV1 cannot authenticate pure inputs".to_string(),
                ));
            }
            CallArg::ImmutableOrOwned(object_ref) => (
                object_ref.object_id,
                Some(object_ref.version),
                Some(object_ref.digest),
            ),
            CallArg::Shared(SharedObjectReference {
                object_id, mutable, ..
            }) => {
                if *mutable {
                    return Err(UserInputError::Unsupported(
                        "MoveAuthenticatorV1 cannot authenticate mutable shared objects"
                            .to_string(),
                    ));
                }

                (*object_id, None, None)
            }
            CallArg::Receiving(_) => {
                return Err(UserInputError::Unsupported(
                    "MoveAuthenticator cannot authenticate receiving objects".to_string(),
                ));
            }
            CallArg::TransactionDependency(_) => {
                return Err(UserInputError::Unsupported(
                    "MoveAuthenticator cannot authenticate transaction dependency inputs"
                        .to_string(),
                ));
            }
            _ => unimplemented!("a new CallArg enum variant was added and needs to be handled"),
        })
    }

    fn input_objects(&self, include_type_arg_packages: bool) -> Vec<InputObjectKind> {
        let mut inputs = self
            .call_args()
            .iter()
            .filter_map(|arg| arg.input_object_kind())
            .chain(self.object_to_authenticate().input_object_kind())
            .collect::<Vec<_>>();
        if include_type_arg_packages {
            inputs.extend(
                self.type_arg_packages()
                    .into_iter()
                    .map(InputObjectKind::MovePackage),
            );
        }
        inputs
    }

    fn type_arg_packages(&self) -> BTreeSet<ObjectId> {
        let mut packages = BTreeSet::new();
        for type_arg in self.type_args() {
            add_type_tag_packages(&mut packages, type_arg);
        }
        packages
    }

    fn receiving_objects(&self) -> Vec<ObjectReference> {
        self.call_args()
            .iter()
            .filter_map(|arg| arg.as_opt_receiving().copied())
            .collect()
    }

    /// Returns all shared input objects used by the MoveAuthenticatorV1,
    /// including those from the object to authenticate.
    fn shared_objects(&self) -> Vec<SharedObjectReference> {
        self.call_args()
            .iter()
            .filter_map(|arg| arg.as_opt_shared())
            .chain(self.object_to_authenticate().as_opt_shared())
            .cloned()
            .collect()
    }

    /// Validity check for MoveAuthenticatorV1.
    fn validity_check(&self, config: &ProtocolConfig) -> UserInputResult {
        // Check that the object to authenticate is valid.
        self.object_to_authenticate_components()?;

        // Inputs validity check.
        //
        // `ProtocolConfig::max_function_parameters` is used to check the call arguments
        // because MoveAuthenticatorV1 is considered as a simple programmable call to a
        // Move function.
        //
        // The limit includes the object to authenticate, the auth context and the tx
        // context, so we subtract 3 here.
        let max_args = (config.max_function_parameters() - 3) as usize;
        fp_ensure!(
            self.call_args().len() < max_args,
            UserInputError::SizeLimitExceeded {
                limit: "maximum arguments in MoveAuthenticatorV1".to_string(),
                value: max_args.to_string()
            }
        );

        fp_ensure!(
            self.receiving_objects().is_empty(),
            UserInputError::Unsupported(
                "MoveAuthenticatorV1 cannot have receiving objects as input".to_string(),
            )
        );
        fp_ensure!(
            self.call_args()
                .iter()
                .all(|arg| !matches!(arg, CallArg::TransactionDependency(_))),
            UserInputError::Unsupported(
                "MoveAuthenticatorV1 cannot have transaction dependency inputs".to_string(),
            )
        );

        // Leave out the packages named by the type arguments. They are allowed,
        // but the checks below reject every package input. The type arguments
        // are checked at the end of this function, and their packages when
        // they are read as inputs of the authenticator.
        let input_objects = self.input_objects(false);

        // An authenticate function cannot derive randomness, so naming the
        // randomness state object only schedules the transaction as
        // randomness-using for nothing. Checked on the object id alone, so it
        // covers the call arguments and the object to authenticate whatever
        // their input kind.
        if config.disallow_randomness_in_move_authenticator() {
            fp_ensure!(
                input_objects
                    .iter()
                    .all(|o| o.object_id() != ObjectId::RANDOMNESS_STATE),
                UserInputError::RandomnessStateIsInMoveAuthenticatorInput {
                    object_id: ObjectId::RANDOMNESS_STATE,
                }
            );
        }

        // Read only the declaration, so validation at a commit decides them the
        // same way on every validator, with or without the object there to
        // read. Without the P-COOL flow the checks on the loaded objects apply
        // these rules.
        if config.enable_pcool_flow() {
            for kind in &input_objects {
                match *kind {
                    InputObjectKind::MovePackage(package_id) => {
                        return Err(UserInputError::PackageIsInMoveAuthenticatorInput {
                            package_id,
                        });
                    }
                    InputObjectKind::SharedMoveObject {
                        id: ObjectId::AUTHENTICATOR_STATE,
                        ..
                    } => {
                        return Err(UserInputError::InaccessibleSystemObject {
                            object_id: ObjectId::AUTHENTICATOR_STATE,
                        });
                    }
                    InputObjectKind::SharedMoveObject {
                        id, mutable: true, ..
                    } => {
                        return Err(UserInputError::MutableSharedIsInMoveAuthenticatorInput {
                            object_id: id,
                        });
                    }
                    InputObjectKind::SharedMoveObject { .. }
                    | InputObjectKind::ImmOrOwnedMoveObject(_) => {}
                }
            }
        }

        let mut used = HashSet::new();
        fp_ensure!(
            input_objects.iter().all(|o| used.insert(o.object_id())),
            UserInputError::DuplicateObjectRefInput
        );

        // Like every other input, the account object must not name a version
        // in or right below the range assigned to canceled transactions. Its
        // kind is settled above, so the version bound is all this leaves.
        self.object_to_authenticate().validity_check(config)?;

        self.call_args()
            .iter()
            .try_for_each(|obj| obj.validity_check(config))?;

        // Type arguments validity check.
        //
        // Each type argument is checked for validity in the same way as it is done for
        // `MoveCall`.
        let mut type_arguments_count = 0;
        self.type_args().iter().try_for_each(|type_arg| {
            crate::transaction::type_tag_validity_check(type_arg, config, &mut type_arguments_count)
        })?;
        if config.disallow_self_identifier_in_transactions() {
            crate::transaction::move_authenticator_identifiers_validity_check(self)?;
        }

        Ok(())
    }
}

impl AuthenticatorTrait for MoveAuthenticator {
    // This function accepts all inputs, as signature verification is performed
    // later on the Move side.
    fn verify_claims<T>(
        &self,
        value: &IntentMessage<T>,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult
    where
        T: Serialize,
    {
        match self {
            Self::V1(v1) => v1.verify_claims(value, author, aux_verify_data),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }

    fn verify_signing_digest(
        &self,
        digest: &SigningDigest,
        author: Address,
        aux_verify_data: &VerifyParams,
    ) -> IotaResult {
        match self {
            Self::V1(v1) => v1.verify_signing_digest(digest, author, aux_verify_data),
            _ => unimplemented!(
                "a new MoveAuthenticator enum variant was added and needs to be handled"
            ),
        }
    }
}

impl AuthenticatorTrait for MoveAuthenticatorV1 {
    // This function accepts all inputs, as signature verification is performed
    // later on the Move side.
    fn verify_claims<T>(
        &self,
        _value: &IntentMessage<T>,
        author: Address,
        _aux_verify_data: &VerifyParams,
    ) -> IotaResult
    where
        T: Serialize,
    {
        if author != self.address() {
            return Err(IotaError::InvalidSignature {
                error: "Invalid author".to_string(),
            });
        };

        Ok(())
    }

    // A Move authenticator carries no signature: its checks run later, in the
    // account's Move function, and none of them is a check of the digest.
    fn verify_signing_digest(
        &self,
        _digest: &SigningDigest,
        _author: Address,
        _aux_verify_data: &VerifyParams,
    ) -> IotaResult {
        Err(IotaError::InvalidSignature {
            error: "A MoveAuthenticator has no signature to check against a signing digest"
                .to_string(),
        })
    }
}
