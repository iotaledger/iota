// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::fmt;

use iota_sdk_move_types::{
    MoveType,
    iota_framework::{
        linked_table::{LinkedTable, Node},
        transaction_deny_rules::{
            TransactionDenyRules, TransactionDenyRulesInnerV1, TransactionDenyRulesInnerV2,
        },
    },
};
use iota_sdk_types::{DenyRuleSet, DenyRuleSetKind, DenyRuleSetV2, Identifier, Version};
use move_core_types::{account_address::AccountAddress, ident_str, identifier::IdentStr};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    IOTA_FRAMEWORK_ADDRESS, IOTA_TRANSACTION_DENY_RULES_OBJECT_ID,
    dynamic_field::get_dynamic_field_from_store,
    error::{IotaError, IotaResult},
    storage::ObjectStore,
};

pub const TRANSACTION_DENY_RULES_MODULE_NAME: &IdentStr = ident_str!("transaction_deny_rules");
pub const TRANSACTION_DENY_RULES_MODULE: Identifier =
    Identifier::from_static("transaction_deny_rules");
pub const TRANSACTION_DENY_RULES_UPDATE_FUNCTION_NAME: Identifier =
    Identifier::from_static("update");
pub const TRANSACTION_DENY_RULES_UPDATE_V2_FUNCTION_NAME: Identifier =
    Identifier::from_static("update_v2");
pub const TRANSACTION_DENY_RULES_CREATE_FUNCTION_NAME: Identifier =
    Identifier::from_static("create");
pub const RESOLVED_IOTA_TRANSACTION_DENY_RULES: (&AccountAddress, &IdentStr, &IdentStr) = (
    &IOTA_FRAMEWORK_ADDRESS,
    ident_str!("transaction_deny_rules"),
    ident_str!("TransactionDenyRules"),
);

/// The initial shared version of the `TransactionDenyRules` object. Returns
/// `None` while the `TransactionDenyRulesCreate` end-of-epoch transaction has
/// not created the object yet.
///
/// # Panics
///
/// Panics if the object exists but is not shared, which would mean the
/// system invariant on the reserved object is broken.
pub fn get_transaction_deny_rules_obj_initial_shared_version(
    object_store: &dyn ObjectStore,
) -> IotaResult<Option<Version>> {
    Ok(object_store
        .try_get_object(&IOTA_TRANSACTION_DENY_RULES_OBJECT_ID)?
        .map(|obj| {
            obj.owner
                .into_opt_shared()
                .expect("TransactionDenyRules object must be shared")
        }))
}

pub const TRANSACTION_DENY_RULES_INNER_V1: u64 = 1;
pub const TRANSACTION_DENY_RULES_INNER_V2: u64 = 2;

/// The full deny rule state read back from the `TransactionDenyRules` object.
/// Returns `None` while the object has not been created yet.
///
/// The object holds its state at either inner version: an object created by
/// an earlier framework stays at the first version until its first update
/// moves it. A first-version state is returned with the switches it has
/// fields for.
///
/// Each deny list is reconstructed by walking its `LinkedTable` from `head`
/// through `node.next` with derived-id child reads. Any node can rebuild the
/// state from its object store alone. Validators seed enforcement and the
/// mirrored on-chain state from this at epoch start.
pub fn get_transaction_deny_rules(
    object_store: &dyn ObjectStore,
) -> IotaResult<Option<DenyRuleSetKind>> {
    let Some(object) = object_store.try_get_object(&IOTA_TRANSACTION_DENY_RULES_OBJECT_ID)? else {
        return Ok(None);
    };
    let iota_sdk_types::ObjectData::Struct(move_object) = &object.data else {
        return Err(IotaError::ObjectDeserialization {
            error: "TransactionDenyRules object must be a Move object".to_string(),
        });
    };
    let rules: TransactionDenyRules = bcs::from_bytes(move_object.contents()).map_err(|err| {
        IotaError::ObjectDeserialization {
            error: format!("failed to decode TransactionDenyRules: {err}"),
        }
    })?;
    let inner_id = rules.inner.id.id.bytes;
    let version = rules.inner.version;
    match version {
        TRANSACTION_DENY_RULES_INNER_V1 => {
            let inner: TransactionDenyRulesInnerV1 =
                get_dynamic_field_from_store(object_store, inner_id, &version)?;
            Ok(Some(
                DenyRuleSet {
                    denied_addresses: walk_linked_table(object_store, &inner.denied_addresses)?
                        .into_iter()
                        .collect(),
                    denied_objects: walk_linked_table(object_store, &inner.denied_objects)?
                        .into_iter()
                        .map(|id| id.bytes)
                        .collect(),
                    denied_packages: walk_linked_table(object_store, &inner.denied_packages)?
                        .into_iter()
                        .map(|id| id.bytes)
                        .collect(),
                    package_publish_disabled: inner.package_publish_disabled,
                    package_upgrade_disabled: inner.package_upgrade_disabled,
                    shared_object_disabled: inner.shared_object_disabled,
                    user_transaction_disabled: inner.user_transaction_disabled,
                    receiving_objects_disabled: inner.receiving_objects_disabled,
                    move_authenticator_disabled: inner.move_authenticator_disabled,
                }
                .into(),
            ))
        }
        TRANSACTION_DENY_RULES_INNER_V2 => {
            let inner: TransactionDenyRulesInnerV2 =
                get_dynamic_field_from_store(object_store, inner_id, &version)?;
            let switches = inner
                .switches
                .contents
                .into_iter()
                .map(|name| {
                    String::from_utf8(name.bytes).map_err(|err| IotaError::ObjectDeserialization {
                        error: format!("TransactionDenyRules switch is not UTF-8: {err}"),
                    })
                })
                .collect::<IotaResult<_>>()?;
            Ok(Some(
                DenyRuleSetV2 {
                    denied_addresses: walk_linked_table(object_store, &inner.denied_addresses)?
                        .into_iter()
                        .collect(),
                    denied_objects: walk_linked_table(object_store, &inner.denied_objects)?
                        .into_iter()
                        .map(|id| id.bytes)
                        .collect(),
                    denied_packages: walk_linked_table(object_store, &inner.denied_packages)?
                        .into_iter()
                        .map(|id| id.bytes)
                        .collect(),
                    switches,
                }
                .into(),
            ))
        }
        _ => Err(IotaError::ObjectDeserialization {
            error: format!("unsupported TransactionDenyRules inner version {version}"),
        }),
    }
}

/// Collects a `LinkedTable`'s keys in list order by following the `next`
/// links. Each entry costs one derived-id child read.
fn walk_linked_table<K>(
    object_store: &dyn ObjectStore,
    table: &LinkedTable<K, bool>,
) -> IotaResult<Vec<K>>
where
    K: MoveType + Serialize + DeserializeOwned + Clone + fmt::Debug,
{
    let table_id = table.id.id.bytes;
    let mut keys = Vec::with_capacity(table.size as usize);
    let mut next = table.head.clone();
    while let Some(key) = next {
        // A cycle in the links would otherwise never terminate. The walk
        // visits at most `size` entries.
        if keys.len() as u64 == table.size {
            return Err(IotaError::ObjectDeserialization {
                error: format!(
                    "LinkedTable {} has more linked entries than its size {}",
                    table_id, table.size
                ),
            });
        }
        let node: Node<K, bool> = get_dynamic_field_from_store(object_store, table_id, &key)?;
        keys.push(key);
        next = node.next;
    }
    if keys.len() as u64 != table.size {
        return Err(IotaError::ObjectDeserialization {
            error: format!(
                "LinkedTable {} links {} entries but its size is {}",
                table_id,
                keys.len(),
                table.size
            ),
        });
    }
    Ok(keys)
}
