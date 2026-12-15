// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use move_binary_format::{CompiledModule, file_format::SignatureToken};
use move_bytecode_utils::resolve_struct;
use move_core_types::{account_address::AccountAddress, ident_str, identifier::IdentStr};

use crate::IOTA_FRAMEWORK_ADDRESS;

pub const RESOLVED_RECEIVING_STRUCT: (&AccountAddress, &IdentStr, &IdentStr) = (
    &IOTA_FRAMEWORK_ADDRESS,
    ident_str!("transfer"),
    ident_str!("Receiving"),
);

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
