// Copyright (c) The Diem Core Contributors
// Copyright (c) The Move Contributors
// Modifications Copyright (c) 2025 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{collections::VecDeque, sync::Arc};

use move_binary_format::errors::PartialVMResult;
use move_core_types::{
    gas_algebra::{InternalGas, InternalGasPerAbstractMemoryUnit, InternalGasPerByte, NumBytes},
    vm_status::sub_status::NFE_BCS_SERIALIZATION_FAILURE,
};
use move_vm_runtime::{
    native_charge_gas_early_exit,
    native_functions::{NativeContext, NativeFunction},
};
use move_vm_types::{
    loaded_data::runtime_types::Type,
    natives::function::NativeResult,
    pop_arg,
    values::{Value, values_impl::Reference},
    views::ValueView,
};
use smallvec::smallvec;

use crate::helpers::make_module_natives;
/// ****************************************************************************
/// native fun to_bytes
///
///   gas cost: size_of(input) * per_input_abstract_unit +
///             max(size_of(output), legacy_min_output_size) * per_byte_serialized
///
/// If getting the type layout or serializing the value fails, `failure` is
/// charged on top of what was charged so far.
///
/// ****************************************************************************
#[derive(Debug, Clone)]
pub struct ToBytesGasParameters {
    pub per_input_abstract_unit: Option<InternalGasPerAbstractMemoryUnit>,
    pub per_byte_serialized: InternalGasPerByte,
    pub legacy_min_output_size: NumBytes,
    pub failure: InternalGas,
}

/// Rust implementation of Move's `native public fun to_bytes<T>(&T):
/// vector<u8>`
#[inline]
fn native_to_bytes(
    gas_params: &ToBytesGasParameters,
    context: &mut NativeContext,
    mut ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    debug_assert!(ty_args.len() == 1);
    debug_assert!(args.len() == 1);

    // pop type and value
    let ref_to_val = pop_arg!(args, Reference);
    let arg_type = ty_args.pop().unwrap();

    // get type layout
    let layout = match context.type_to_type_layout(&arg_type)? {
        Some(layout) => layout,
        None => {
            // If we run out of gas when charging for failure, we don't want the
            // `OUT_OF_GAS` error to mask the actual error
            // `NFE_BCS_SERIALIZATION_FAILURE`, so we saturate deduction at 0
            context.charge_gas(gas_params.failure);
            return Ok(NativeResult::err(
                context.gas_used(),
                NFE_BCS_SERIALIZATION_FAILURE,
            ));
        }
    };
    if let Some(per_input_abstract_unit) = gas_params.per_input_abstract_unit {
        let size = ref_to_val.abstract_memory_size(true);
        native_charge_gas_early_exit!(context, per_input_abstract_unit * size);
    }

    // serialize value
    let serialized_value = match ref_to_val.simple_serialize(&layout)? {
        Some(serialized_value) => serialized_value,
        None => {
            // If we run out of gas when charging for failure, we don't want the
            // `OUT_OF_GAS` error to mask the actual error
            // `NFE_BCS_SERIALIZATION_FAILURE`, so we saturate deduction at 0
            context.charge_gas(gas_params.failure);
            return Ok(NativeResult::err(
                context.gas_used(),
                NFE_BCS_SERIALIZATION_FAILURE,
            ));
        }
    };
    native_charge_gas_early_exit!(
        context,
        gas_params.per_byte_serialized
            * std::cmp::max(
                NumBytes::new(serialized_value.len() as u64),
                gas_params.legacy_min_output_size,
            )
    );

    Ok(NativeResult::ok(
        context.gas_used(),
        smallvec![Value::vector_u8(serialized_value)],
    ))
}

pub fn make_native_to_bytes(gas_params: ToBytesGasParameters) -> NativeFunction {
    Arc::new(
        move |context, ty_args, args| -> PartialVMResult<NativeResult> {
            native_to_bytes(&gas_params, context, ty_args, args)
        },
    )
}

/// ****************************************************************************
/// module
/// ****************************************************************************
#[derive(Debug, Clone)]
pub struct GasParameters {
    pub to_bytes: ToBytesGasParameters,
}

pub fn make_all(gas_params: GasParameters) -> impl Iterator<Item = (String, NativeFunction)> {
    let natives = [("to_bytes", make_native_to_bytes(gas_params.to_bytes))];

    make_module_natives(natives)
}
