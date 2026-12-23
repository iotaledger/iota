// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_move_types::iota_framework::{object::ID, transfer::Receiving};
use iota_sdk_types::{Argument, StructTag, TypeTag};
use iota_types::{error::ExecutionError, execution::ExecutionResult, invariant_violation};

use crate::{
    execution_value::{RawValueType, Value},
    type_resolver::TypeTagResolver,
};

pub type TransactionIndex = usize;

pub trait ExecutionMode {
    /// All updates to a Arguments used in that Command
    type ArgumentUpdates;
    /// the gathered results from batched executions
    type ExecutionResults;

    /// Controls the calling of arbitrary Move functions
    fn allow_arbitrary_function_calls() -> bool;

    /// Controls calling private and `public(package)` native functions
    /// directly. Only checked when `allow_arbitrary_function_calls` is set.
    fn allow_non_public_native_calls() -> bool;

    /// Controls the ability to instantiate any Move function parameter with a
    /// Pure call arg.  In other words, you can instantiate any struct or
    /// object or other value with its BCS byte
    fn allow_arbitrary_values() -> bool;

    /// Do not perform conservation checks after execution.
    fn skip_conservation_checks() -> bool;

    /// If not set, the package ID should be calculated like an object and an
    /// UpgradeCap is produced
    fn packages_are_predefined() -> bool;

    fn empty_arguments() -> Self::ArgumentUpdates;

    fn empty_results() -> Self::ExecutionResults;

    fn add_argument_update(
        resolver: &impl TypeTagResolver,
        acc: &mut Self::ArgumentUpdates,
        arg: Argument,
        _new_value: &Value,
    ) -> Result<(), ExecutionError>;

    fn finish_command(
        resolver: &impl TypeTagResolver,
        acc: &mut Self::ExecutionResults,
        argument_updates: Self::ArgumentUpdates,
        command_result: &[Value],
    ) -> Result<(), ExecutionError>;

    /// Whether to allow passing in `AuthContext` as an argument to Move
    /// functions.
    fn allow_auth_context() -> bool;

    // == Arg/Result V2 ==

    const TRACK_EXECUTION: bool;

    fn add_argument_update_v2(
        acc: &mut Self::ArgumentUpdates,
        arg: Argument,
        bytes: Vec<u8>,
        type_: TypeTag,
    ) -> Result<(), ExecutionError>;

    fn finish_command_v2(
        acc: &mut Self::ExecutionResults,
        argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError>;
}

#[derive(Copy, Clone)]
pub struct Normal;

impl ExecutionMode for Normal {
    type ArgumentUpdates = ();
    type ExecutionResults = ();

    fn allow_arbitrary_function_calls() -> bool {
        false
    }

    fn allow_non_public_native_calls() -> bool {
        false
    }

    fn allow_arbitrary_values() -> bool {
        false
    }

    fn skip_conservation_checks() -> bool {
        false
    }

    fn packages_are_predefined() -> bool {
        false
    }

    fn empty_arguments() -> Self::ArgumentUpdates {}

    fn empty_results() -> Self::ExecutionResults {}

    fn add_argument_update(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _new_value: &Value,
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn finish_command(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Self::ArgumentUpdates,
        _command_result: &[Value],
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn allow_auth_context() -> bool {
        false
    }

    const TRACK_EXECUTION: bool = false;

    fn add_argument_update_v2(
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _bytes: Vec<u8>,
        _type_: TypeTag,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }

    fn finish_command_v2(
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        _command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }
}

/// Execution mode for a call to a private Move function that the node makes
/// on behalf of a user transaction, in a PTB the node builds itself. The same
/// as `Normal`, except that private and `public(package)` functions can be
/// called.
#[derive(Copy, Clone)]
pub struct PrivateCall;

impl ExecutionMode for PrivateCall {
    type ArgumentUpdates = ();
    type ExecutionResults = ();

    fn allow_arbitrary_function_calls() -> bool {
        true
    }

    fn allow_non_public_native_calls() -> bool {
        // the node only calls private Move functions, never a native directly
        false
    }

    fn allow_arbitrary_values() -> bool {
        false
    }

    fn skip_conservation_checks() -> bool {
        false
    }

    fn packages_are_predefined() -> bool {
        false
    }

    fn empty_arguments() -> Self::ArgumentUpdates {}

    fn empty_results() -> Self::ExecutionResults {}

    fn add_argument_update(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _new_value: &Value,
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn finish_command(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Self::ArgumentUpdates,
        _command_result: &[Value],
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn allow_auth_context() -> bool {
        false
    }

    const TRACK_EXECUTION: bool = false;

    fn add_argument_update_v2(
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _bytes: Vec<u8>,
        _type_: TypeTag,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }

    fn finish_command_v2(
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        _command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }
}

#[derive(Copy, Clone)]
pub struct Genesis;

impl ExecutionMode for Genesis {
    type ArgumentUpdates = ();
    type ExecutionResults = ();

    fn allow_arbitrary_function_calls() -> bool {
        true
    }

    fn allow_non_public_native_calls() -> bool {
        true
    }

    fn allow_arbitrary_values() -> bool {
        true
    }

    fn packages_are_predefined() -> bool {
        true
    }

    fn skip_conservation_checks() -> bool {
        false
    }

    fn empty_arguments() -> Self::ArgumentUpdates {}

    fn empty_results() -> Self::ExecutionResults {}

    fn add_argument_update(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _new_value: &Value,
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn finish_command(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Self::ArgumentUpdates,
        _command_result: &[Value],
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn allow_auth_context() -> bool {
        false
    }

    const TRACK_EXECUTION: bool = false;

    fn add_argument_update_v2(
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _bytes: Vec<u8>,
        _type_: TypeTag,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }

    fn finish_command_v2(
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        _command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }
}

#[derive(Copy, Clone)]
pub struct System;

/// Execution mode for executing a system transaction, including the epoch
/// change transaction and the consensus commit prologue. In this mode, we allow
/// calls to any function bypassing visibility.
impl ExecutionMode for System {
    type ArgumentUpdates = ();
    type ExecutionResults = ();

    fn allow_arbitrary_function_calls() -> bool {
        // allows bypassing visibility for system calls
        true
    }

    fn allow_non_public_native_calls() -> bool {
        true
    }

    fn allow_arbitrary_values() -> bool {
        // System transactions (e.g. RandomnessStateUpdate) need to pass
        // arbitrary pure values such as random bytes.
        true
    }

    fn skip_conservation_checks() -> bool {
        false
    }

    fn packages_are_predefined() -> bool {
        true
    }

    fn empty_arguments() -> Self::ArgumentUpdates {}

    fn empty_results() -> Self::ExecutionResults {}

    fn add_argument_update(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _new_value: &Value,
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn finish_command(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Self::ArgumentUpdates,
        _command_result: &[Value],
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn allow_auth_context() -> bool {
        false
    }

    const TRACK_EXECUTION: bool = false;

    fn add_argument_update_v2(
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _bytes: Vec<u8>,
        _type_: TypeTag,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }

    fn finish_command_v2(
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        _command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }
}

#[derive(Copy, Clone)]
pub struct Authentication;

impl ExecutionMode for Authentication {
    type ArgumentUpdates = ();
    type ExecutionResults = ();

    fn allow_arbitrary_function_calls() -> bool {
        false
    }

    fn allow_non_public_native_calls() -> bool {
        false
    }

    fn allow_arbitrary_values() -> bool {
        false
    }

    fn skip_conservation_checks() -> bool {
        false
    }

    fn packages_are_predefined() -> bool {
        false
    }

    fn empty_arguments() -> Self::ArgumentUpdates {}

    fn empty_results() -> Self::ExecutionResults {}

    fn add_argument_update(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _new_value: &Value,
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn finish_command(
        _resolver: &impl TypeTagResolver,
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Self::ArgumentUpdates,
        _command_result: &[Value],
    ) -> Result<(), ExecutionError> {
        Ok(())
    }

    fn allow_auth_context() -> bool {
        true
    }

    const TRACK_EXECUTION: bool = false;

    fn add_argument_update_v2(
        _acc: &mut Self::ArgumentUpdates,
        _arg: Argument,
        _bytes: Vec<u8>,
        _type_: TypeTag,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }

    fn finish_command_v2(
        _acc: &mut Self::ExecutionResults,
        _argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        _command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError> {
        invariant_violation!("should not be called");
    }
}

/// WARNING! Using this mode will bypass all normal checks around Move entry
/// functions! This includes the various rules for function arguments, meaning
/// any object can be created just from BCS bytes!
pub struct DevInspect<const SKIP_ALL_CHECKS: bool>;

impl<const SKIP_ALL_CHECKS: bool> ExecutionMode for DevInspect<SKIP_ALL_CHECKS> {
    type ArgumentUpdates = Vec<(Argument, Vec<u8>, TypeTag)>;
    type ExecutionResults = Vec<ExecutionResult>;

    fn allow_arbitrary_function_calls() -> bool {
        SKIP_ALL_CHECKS
    }

    fn allow_non_public_native_calls() -> bool {
        false
    }

    fn allow_arbitrary_values() -> bool {
        SKIP_ALL_CHECKS
    }

    fn skip_conservation_checks() -> bool {
        SKIP_ALL_CHECKS
    }

    fn packages_are_predefined() -> bool {
        false
    }

    fn empty_arguments() -> Self::ArgumentUpdates {
        vec![]
    }

    fn empty_results() -> Self::ExecutionResults {
        vec![]
    }

    fn add_argument_update(
        resolver: &impl TypeTagResolver,
        acc: &mut Self::ArgumentUpdates,
        arg: Argument,
        new_value: &Value,
    ) -> Result<(), ExecutionError> {
        let (bytes, type_tag) = value_to_bytes_and_tag(resolver, new_value)?;
        acc.push((arg, bytes, type_tag));
        Ok(())
    }

    fn finish_command(
        resolver: &impl TypeTagResolver,
        acc: &mut Self::ExecutionResults,
        argument_updates: Self::ArgumentUpdates,
        command_result: &[Value],
    ) -> Result<(), ExecutionError> {
        let command_bytes = command_result
            .iter()
            .map(|value| value_to_bytes_and_tag(resolver, value))
            .collect::<Result<_, _>>()?;
        acc.push((argument_updates, command_bytes));
        Ok(())
    }

    fn allow_auth_context() -> bool {
        false
    }

    const TRACK_EXECUTION: bool = true;

    fn add_argument_update_v2(
        acc: &mut Self::ArgumentUpdates,
        arg: Argument,
        bytes: Vec<u8>,
        type_: TypeTag,
    ) -> Result<(), ExecutionError> {
        acc.push((arg, bytes, type_));
        Ok(())
    }

    fn finish_command_v2(
        acc: &mut Self::ExecutionResults,
        argument_updates: Vec<(Argument, Vec<u8>, TypeTag)>,
        command_result: Vec<(Vec<u8>, TypeTag)>,
    ) -> Result<(), ExecutionError> {
        acc.push((argument_updates, command_result));
        Ok(())
    }
}

fn value_to_bytes_and_tag(
    resolver: &impl TypeTagResolver,
    value: &Value,
) -> Result<(Vec<u8>, TypeTag), ExecutionError> {
    let (type_tag, bytes) = match value {
        Value::Object(obj) => {
            let tag = resolver.get_type_tag(&obj.type_)?;
            let mut bytes = vec![];
            obj.write_bcs_bytes(&mut bytes, None)?;
            (tag, bytes)
        }
        Value::Raw(RawValueType::Any, bytes) => {
            // this case shouldn't happen
            (TypeTag::Vector(Box::new(TypeTag::U8)), bytes.clone())
        }
        Value::Raw(RawValueType::Loaded { ty, .. }, bytes) => {
            let tag = resolver.get_type_tag(ty)?;
            (tag, bytes.clone())
        }
        Value::Receiving(id, seqno, assigned_type) => {
            let Some(ty) = assigned_type else {
                invariant_violation!("Receiving value used before type assignment");
            };
            let value_type = resolver.get_type_tag(ty)?;
            (
                StructTag::new_transfer_receiving(value_type).into(),
                bcs::to_bytes(&Receiving::<()>::new(ID::new(*id), seqno.as_u64()))
                    .expect("a Receiving value always serializes to BCS"),
            )
        }
    };
    Ok((bytes, type_tag))
}
