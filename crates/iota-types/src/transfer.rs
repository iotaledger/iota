// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_move_types::iota_framework::transfer::Receiving;
use move_binary_format::{CompiledModule, file_format::SignatureToken};
use move_bytecode_utils::resolve_struct;
use move_core_types::{account_address::AccountAddress, ident_str, identifier::IdentStr};

use crate::IOTA_FRAMEWORK_ADDRESS;

pub const RESOLVED_RECEIVING_STRUCT: (&AccountAddress, &IdentStr, &IdentStr) = (
    &IOTA_FRAMEWORK_ADDRESS,
    ident_str!("transfer"),
    ident_str!("Receiving"),
);

mod receiving_ext {
    pub trait Sealed {}
    impl<T> Sealed for super::Receiving<T> {}
}

pub trait ReceivingExt: Sized + receiving_ext::Sealed {
    /// # Panics
    ///
    /// If BCS serialization fails, which it cannot for this type.
    fn to_bcs_bytes(&self) -> Vec<u8>;
}

impl<T> ReceivingExt for Receiving<T> {
    fn to_bcs_bytes(&self) -> Vec<u8> {
        bcs::to_bytes(self).expect("a Receiving value always serializes to BCS")
    }
}

pub fn is_receiving(view: &CompiledModule, s: &SignatureToken) -> bool {
    use SignatureToken as S;
    match s {
        S::MutableReference(inner) | S::Reference(inner) => is_receiving(view, inner),
        S::DatatypeInstantiation(inst) => {
            let (idx, type_args) = &**inst;
            let struct_tag = resolve_struct(view, *idx);
            struct_tag == RESOLVED_RECEIVING_STRUCT && type_args.len() == 1
        }
        _ => false,
    }
}
