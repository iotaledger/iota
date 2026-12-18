// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use iota_sdk_move_types::{
    MoveType,
    iota_framework::{
        config::{Config, Setting},
        deny_list::{AddressKey, ConfigKey, ConfigWriteCap, GlobalPauseKey},
        dynamic_object_field::Wrapper,
    },
};
use iota_sdk_types::{Address, Identifier, ObjectId, StructTag, Version};
use serde::{Serialize, de::DeserializeOwned};
use tracing::{error, instrument};

use crate::{
    IOTA_DENY_LIST_OBJECT_ID,
    base_types::EpochId,
    dynamic_field::get_dynamic_field_from_store,
    error::{
        ExecutionError, ExecutionErrorKind, IotaError, IotaResult, UserInputError, UserInputResult,
    },
    object::Object,
    storage::{DenyListResult, ObjectStore},
    transaction::{InputObjects, ReceivingObjects},
};

pub const DENY_LIST_CREATE_FUNC: Identifier = Identifier::from_static("create");

pub const DENY_LIST_COIN_TYPE_INDEX: u64 = 0;

pub const CONFIG_SETTING_DYNAMIC_FIELD_SIZE_FOR_GAS: usize = 1000;

/// Returns `Ok(())` if no input or receiving object's coin type is on a deny
/// list for the given `address`.
///
/// The check reads the latest deny-list value, so denials take effect
/// immediately; the result depends on how far the validator's execution has
/// progressed, making it suitable only for validator-local decisions, such as
/// pre-consensus admission. Post-consensus validation uses
/// [`coin_deny_list_v1_denial`] instead.
#[instrument(level = "trace", skip_all)]
pub fn check_coin_deny_list_v1(
    address: Address,
    tx_input_objects: &InputObjects,
    tx_receiving_objects: &ReceivingObjects,
    per_authenticator_input_objects: &Vec<&InputObjects>,
    object_store: &dyn ObjectStore,
) -> UserInputResult {
    let coin_types = input_object_coin_types_for_denylist_check(
        tx_input_objects,
        tx_receiving_objects,
        per_authenticator_input_objects,
    );

    match coin_type_denial(address, coin_types, object_store) {
        Some(CoinTypeDenial::GlobalPause(coin_type)) => {
            Err(UserInputError::CoinTypeGlobalPause { coin_type })
        }
        Some(CoinTypeDenial::AddressDenied(coin_type)) => {
            Err(UserInputError::AddressDeniedForCoin { address, coin_type })
        }
        None => Ok(()),
    }
}

/// Fails if `sender` is denied for one of `coin_types`, or one of them is
/// paused for every address. `coin_types` are the coin types of the coins the
/// Move code received. This is the check that [`check_coin_deny_list_v1`] makes
/// before submission, here with the deny list read as it stood at the start of
/// `cur_epoch`, so every validator reaches the same result.
///
/// # Panics
///
/// Panics if `object_store` fails to read the deny list. Reading the failure
/// as not denied, or as an execution error, would give effects that differ
/// from those of the other validators.
pub fn check_coin_deny_list_v1_for_sender_during_execution(
    sender: Address,
    coin_types: BTreeSet<String>,
    cur_epoch: EpochId,
    object_store: &dyn ObjectStore,
) -> Result<(), ExecutionError> {
    let denial = try_coin_type_denial(sender, coin_types, object_store, Some(cur_epoch))
        .expect("the deny list must be readable during execution");
    match denial {
        Some(CoinTypeDenial::GlobalPause(coin_type)) => Err(ExecutionError::new(
            ExecutionErrorKind::CoinTypeGlobalPause { coin_type },
            None,
        )),
        Some(CoinTypeDenial::AddressDenied(coin_type)) => Err(ExecutionError::new(
            ExecutionErrorKind::AddressDeniedForCoin {
                address: sender,
                coin_type,
            },
            None,
        )),
        None => Ok(()),
    }
}

/// The error [`check_coin_deny_list_v1`] gives when `address` may not use one
/// of `coin_types`, or `None` if it may use them all. Types are checked in
/// sorted order, and for each type a global pause before a denial of `address`,
/// so the same deny list always gives the same error.
///
/// Meant for post-consensus validation, where `object_store` answers as of a
/// commit: a missing deny-list entry reads as not denied, and any other error
/// of `object_store` is returned instead of being read as not denied, which
/// would differ between validators.
pub fn coin_deny_list_v1_denial(
    address: Address,
    coin_types: BTreeSet<String>,
    object_store: &dyn ObjectStore,
) -> IotaResult<Option<UserInputError>> {
    for coin_type in coin_types {
        let Some(deny_list) = try_get_per_type_coin_deny_list_v1(&coin_type, object_store)? else {
            continue;
        };

        if try_read_config_setting(object_store, &deny_list, GlobalPauseKey::default(), None)?
            .unwrap_or(false)
        {
            return Ok(Some(UserInputError::CoinTypeGlobalPause { coin_type }));
        }

        if try_read_config_setting(object_store, &deny_list, AddressKey(address), None)?
            .unwrap_or(false)
        {
            return Ok(Some(UserInputError::AddressDeniedForCoin {
                address,
                coin_type,
            }));
        }
    }

    Ok(None)
}

/// A coin type an address may not use, and the reason: the type is paused
/// for every address, or the address is denied for it.
enum CoinTypeDenial {
    GlobalPause(String),
    AddressDenied(String),
}

/// Returns the first of `coin_types` (in sorted order) that `address` may
/// not use, with the reason, or `None` if it may use them all. For each type,
/// a global pause is checked before a denial of `address`, in the latest deny
/// list. Every error of `object_store` reads as not denied, as for
/// [`get_per_type_coin_deny_list_v1`]; [`try_coin_type_denial`] returns them.
fn coin_type_denial(
    address: Address,
    coin_types: BTreeSet<String>,
    object_store: &dyn ObjectStore,
) -> Option<CoinTypeDenial> {
    for coin_type in coin_types {
        let Some(deny_list) = get_per_type_coin_deny_list_v1(&coin_type, object_store) else {
            continue;
        };

        if check_global_pause(&deny_list, object_store, None) {
            return Some(CoinTypeDenial::GlobalPause(coin_type));
        }

        if check_address_denied_by_config(&deny_list, address, object_store, None) {
            return Some(CoinTypeDenial::AddressDenied(coin_type));
        }
    }

    None
}

/// [`coin_type_denial`] that returns the errors of `object_store` other than
/// a missing or undecodable entry.
fn try_coin_type_denial(
    address: Address,
    coin_types: BTreeSet<String>,
    object_store: &dyn ObjectStore,
    cur_epoch: Option<EpochId>,
) -> IotaResult<Option<CoinTypeDenial>> {
    for coin_type in coin_types {
        let Some(deny_list) = try_get_per_type_coin_deny_list_v1(&coin_type, object_store)? else {
            continue;
        };

        if try_read_config_setting(
            object_store,
            &deny_list,
            GlobalPauseKey::default(),
            cur_epoch,
        )?
        .unwrap_or(false)
        {
            return Ok(Some(CoinTypeDenial::GlobalPause(coin_type)));
        }

        if try_read_config_setting(object_store, &deny_list, AddressKey(address), cur_epoch)?
            .unwrap_or(false)
        {
            return Ok(Some(CoinTypeDenial::AddressDenied(coin_type)));
        }
    }

    Ok(None)
}

/// Returns 1) whether the coin deny list check passed,
///         2) the deny lists checked
///         2) the number of regulated coin owners checked.
///
/// # Panics
///
/// Panics if `object_store` fails to read the deny list. Reading the failure
/// as not denied, or as an execution error, would give effects that differ
/// from those of the other validators.
pub fn check_coin_deny_list_v1_during_execution(
    written_objects: &BTreeMap<ObjectId, Object>,
    cur_epoch: EpochId,
    object_store: &dyn ObjectStore,
) -> DenyListResult {
    let mut new_coin_owners = BTreeMap::new();
    for obj in written_objects.values() {
        if obj.is_gas_coin() {
            continue;
        }
        let Some(coin_type) = obj.opt_coin_type() else {
            continue;
        };
        let Some(owner) = obj.owner.as_opt_address() else {
            continue;
        };
        new_coin_owners
            .entry(coin_type.to_canonical_string(false))
            .or_insert_with(BTreeSet::new)
            .insert(*owner);
    }
    let num_non_gas_coin_owners = new_coin_owners.values().map(|v| v.len() as u64).sum();
    let new_regulated_coin_owners = new_coin_owners
        .into_iter()
        .filter_map(|(coin_type, owners)| {
            let deny_list_config = try_get_per_type_coin_deny_list_v1(&coin_type, object_store)
                .expect("the deny list must be readable during execution")?;
            Some((coin_type, (deny_list_config, owners)))
        })
        .collect::<BTreeMap<_, _>>();
    let result =
        check_new_regulated_coin_owners(new_regulated_coin_owners, cur_epoch, object_store);
    // `num_non_gas_coin_owners` is used to charge for gas. As such we must be
    // extremely careful to not use a number that is not consistent across all
    // validators. For example, relying on the number of coins with a deny list
    // is _not_ consistent since the deny list is created on the first addition
    // to the deny list. But the total number of coins/owners denied would
    // be consistent since we rely on the results from the last epoch (i.e. relying
    // on the Config's internal invariants)
    DenyListResult {
        result,
        num_non_gas_coin_owners,
    }
}

/// Fails if one of the coin types in `new_regulated_coin_owners` is paused for
/// every address, or one of its new owners is denied for it, with the deny
/// lists read as they stood at the start of `cur_epoch`.
///
/// # Panics
///
/// Panics if `object_store` fails to read the deny list.
fn check_new_regulated_coin_owners(
    new_regulated_coin_owners: BTreeMap<String, (Config<ConfigWriteCap>, BTreeSet<Address>)>,
    cur_epoch: EpochId,
    object_store: &dyn ObjectStore,
) -> Result<(), ExecutionError> {
    for (coin_type, (deny_list, owners)) in new_regulated_coin_owners {
        if try_read_config_setting(
            object_store,
            &deny_list,
            GlobalPauseKey::default(),
            Some(cur_epoch),
        )
        .expect("the deny list must be readable during execution")
        .unwrap_or(false)
        {
            return Err(ExecutionError::new(
                ExecutionErrorKind::CoinTypeGlobalPause { coin_type },
                None,
            ));
        }
        for owner in owners {
            if try_read_config_setting(object_store, &deny_list, AddressKey(owner), Some(cur_epoch))
                .expect("the deny list must be readable during execution")
                .unwrap_or(false)
            {
                return Err(ExecutionError::new(
                    ExecutionErrorKind::AddressDeniedForCoin {
                        address: owner,
                        coin_type,
                    },
                    None,
                ));
            }
        }
    }
    Ok(())
}

/// The deny-list config of `coin_type`, or `None` if it has none. Every error
/// of `object_store` also reads as `None`, so as not denied, which suits only
/// a decision local to the validator, such as pre-consensus admission. A read
/// that every validator must agree on goes through
/// [`coin_deny_list_v1_denial()`], which returns those errors, or through
/// [`check_coin_deny_list_v1_during_execution()`] or
/// [`check_coin_deny_list_v1_for_sender_during_execution()`], which panic on
/// them.
#[instrument(level = "trace", skip_all)]
pub fn get_per_type_coin_deny_list_v1(
    coin_type: &String,
    object_store: &dyn ObjectStore,
) -> Option<Config<ConfigWriteCap>> {
    try_get_per_type_coin_deny_list_v1(coin_type, object_store)
        .ok()
        .flatten()
}

/// [`get_per_type_coin_deny_list_v1`] that returns the errors of
/// `object_store` other than a missing or undecodable entry.
fn try_get_per_type_coin_deny_list_v1(
    coin_type: &String,
    object_store: &dyn ObjectStore,
) -> IotaResult<Option<Config<ConfigWriteCap>>> {
    let config_key = Wrapper {
        name: ConfigKey {
            per_type_index: DENY_LIST_COIN_TYPE_INDEX,
            per_type_key: coin_type.as_bytes().to_vec(),
        },
    };
    // TODO: Consider caching the config object UID to avoid repeat deserialization.
    absent_if_missing(get_dynamic_field_from_store(
        object_store,
        IOTA_DENY_LIST_OBJECT_ID,
        &config_key,
    ))
}

/// A dynamic-field read with a missing or undecodable field as `None`, both
/// the same on every store holding the same objects, and every other error
/// returned.
fn absent_if_missing<V>(read: Result<V, IotaError>) -> IotaResult<Option<V>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(IotaError::DynamicFieldNotExists { .. } | IotaError::DynamicFieldRead(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[instrument(level = "trace", skip_all)]
pub fn check_address_denied_by_config(
    deny_config: &Config<ConfigWriteCap>,
    address: Address,
    object_store: &dyn ObjectStore,
    cur_epoch: Option<EpochId>,
) -> bool {
    let address_key = AddressKey(address);
    read_config_setting(object_store, deny_config, address_key, cur_epoch).unwrap_or(false)
}

#[instrument(level = "trace", skip_all)]
pub fn check_global_pause(
    deny_config: &Config<ConfigWriteCap>,
    object_store: &dyn ObjectStore,
    cur_epoch: Option<EpochId>,
) -> bool {
    let global_pause_key = GlobalPauseKey::default();
    read_config_setting(object_store, deny_config, global_pause_key, cur_epoch).unwrap_or(false)
}

pub fn get_deny_list_root_object(object_store: &dyn ObjectStore) -> Option<Object> {
    match object_store.get_object(&IOTA_DENY_LIST_OBJECT_ID) {
        Some(obj) => Some(obj),
        None => {
            error!("Deny list object not found");
            None
        }
    }
}

pub fn get_deny_list_obj_initial_shared_version(object_store: &dyn ObjectStore) -> Version {
    get_deny_list_root_object(object_store)
        .map(|obj| {
            obj.owner
                .into_opt_shared()
                .expect("Deny list object must be shared")
        })
        .expect("Deny list object must exist")
}

/// Fetches the setting from a particular config.
/// Reads the value of the setting, giving `newer_value` if the current epoch is
/// greater than `newer_value_epoch`, and `older_value_opt` otherwise.
/// If `cur_epoch` is `None`, the `newer_value` is always returned.
/// Every error of `object_store` reads as `None`, as for
/// [`get_per_type_coin_deny_list_v1`]; [`try_read_config_setting`] returns
/// them.
fn read_config_setting<K, V>(
    object_store: &dyn ObjectStore,
    config: &Config<ConfigWriteCap>,
    setting_name: K,
    cur_epoch: Option<EpochId>,
) -> Option<V>
where
    K: MoveType + Serialize + DeserializeOwned + fmt::Debug,
    V: Clone + Serialize + DeserializeOwned + fmt::Debug,
{
    try_read_config_setting(object_store, config, setting_name, cur_epoch)
        .ok()
        .flatten()
}

/// [`read_config_setting`] that returns the errors of `object_store` other
/// than a missing or undecodable setting.
fn try_read_config_setting<K, V>(
    object_store: &dyn ObjectStore,
    config: &Config<ConfigWriteCap>,
    setting_name: K,
    cur_epoch: Option<EpochId>,
) -> IotaResult<Option<V>>
where
    K: MoveType + Serialize + DeserializeOwned + fmt::Debug,
    V: Clone + Serialize + DeserializeOwned + fmt::Debug,
{
    let setting: Option<Setting<V>> = absent_if_missing(get_dynamic_field_from_store(
        object_store,
        *config.id.object_id(),
        &setting_name,
    ))?;
    Ok(setting.and_then(|setting| setting.read_value(cur_epoch).cloned()))
}

/// Returns all unique coin types in canonical string form from the input
/// objects and receiving objects. It filters out IOTA coins since it's known
/// that it's not a regulated coin.
#[instrument(level = "trace", skip_all)]
fn input_object_coin_types_for_denylist_check(
    tx_input_objects: &InputObjects,
    tx_receiving_objects: &ReceivingObjects,
    per_authenticator_input_objects: &Vec<&InputObjects>,
) -> BTreeSet<String> {
    let all_objects =
        tx_input_objects
            .iter_objects()
            .chain(tx_receiving_objects.iter_objects())
            .chain(per_authenticator_input_objects.iter().flat_map(
                |authenticator_input_objects| authenticator_input_objects.iter_objects(),
            ));
    coin_types_for_denylist_check(all_objects)
}

/// Returns all unique coin types of `objects` in canonical string form. It
/// filters out IOTA coins since it's known that it's not a regulated coin.
pub fn coin_types_for_denylist_check<'a>(
    objects: impl IntoIterator<Item = &'a Object>,
) -> BTreeSet<String> {
    objects
        .into_iter()
        .filter_map(coin_type_of_object_for_denylist_check)
        .collect()
}

/// Returns the coin type of `object` in canonical string form, as
/// [`coin_type_for_denylist_check`] gives it for the object's type. It
/// returns `None` for an object that is not a Move object.
pub fn coin_type_of_object_for_denylist_check(object: &Object) -> Option<String> {
    object
        .as_opt_struct()
        .and_then(|move_object| coin_type_for_denylist_check(move_object.struct_tag()))
}

/// Returns the coin type of `struct_tag` in canonical string form. It returns
/// `None` for a type that is not a coin, and for the IOTA coin since it's known
/// that it's not a regulated coin.
pub fn coin_type_for_denylist_check(struct_tag: &StructTag) -> Option<String> {
    if struct_tag.is_gas_coin() {
        None
    } else {
        struct_tag
            .opt_coin_type()
            .map(|coin_type| coin_type.to_canonical_string(false))
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use iota_sdk_types::{MoveStruct, Owner, TransactionDigest, TypeTag};

    use super::*;
    use crate::{
        object::{MoveStructExt, OBJECT_START_VERSION},
        storage::error::{Error as StorageError, Result as StorageResult},
    };

    /// An object store whose every read fails, as a failing database would.
    struct FailingObjectStore;

    impl ObjectStore for FailingObjectStore {
        fn try_get_object(&self, _object_id: &ObjectId) -> StorageResult<Option<Object>> {
            Err(StorageError::custom("read failed"))
        }

        fn try_get_object_by_key(
            &self,
            _object_id: &ObjectId,
            _version: Version,
        ) -> StorageResult<Option<Object>> {
            Err(StorageError::custom("read failed"))
        }
    }

    fn regulated_coin_types() -> BTreeSet<String> {
        BTreeSet::from(["0xabc::regulated_coin::REGULATED_COIN".to_owned()])
    }

    #[test]
    #[should_panic(expected = "the deny list must be readable during execution")]
    fn received_coin_check_panics_when_the_deny_list_cannot_be_read() {
        let _ = check_coin_deny_list_v1_for_sender_during_execution(
            Address::random(),
            regulated_coin_types(),
            1,
            &FailingObjectStore,
        );
    }

    #[test]
    fn received_coin_check_passes_without_a_deny_list() {
        let store: BTreeMap<ObjectId, Object> = BTreeMap::new();

        check_coin_deny_list_v1_for_sender_during_execution(
            Address::random(),
            regulated_coin_types(),
            1,
            &store,
        )
        .unwrap();
    }

    /// Written objects that hold one coin of a type other than IOTA, owned by
    /// an address, so that [`check_coin_deny_list_v1_during_execution()`]
    /// looks up the deny list of that type.
    fn written_regulated_coin() -> BTreeMap<ObjectId, Object> {
        let coin_type = TypeTag::from_str("0xabc::regulated_coin::REGULATED_COIN").unwrap();
        let coin = Object::new_move(
            MoveStruct::new_coin(coin_type, OBJECT_START_VERSION, ObjectId::random(), 1),
            Owner::Address(Address::random()),
            TransactionDigest::GENESIS_MARKER,
        );

        BTreeMap::from([(coin.id(), coin)])
    }

    /// Reading the failure as not denied would let a transfer to a denied
    /// address succeed on the node whose read failed, while the other nodes
    /// fail it.
    #[test]
    #[should_panic(expected = "the deny list must be readable during execution")]
    fn written_coin_check_panics_when_deny_list_cannot_be_read() {
        check_coin_deny_list_v1_during_execution(&written_regulated_coin(), 1, &FailingObjectStore);
    }

    /// The coin's owner is still counted, since the gas charged for coin
    /// transfers does not depend on whether the coin type has a deny list.
    #[test]
    fn written_coin_check_passes_without_deny_list() {
        let store: BTreeMap<ObjectId, Object> = BTreeMap::new();

        let DenyListResult {
            result,
            num_non_gas_coin_owners,
        } = check_coin_deny_list_v1_during_execution(&written_regulated_coin(), 1, &store);

        result.unwrap();
        assert_eq!(num_non_gas_coin_owners, 1);
    }
}
