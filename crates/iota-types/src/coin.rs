// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_move_types::iota_framework::{
    balance::{Balance, Supply},
    coin::Coin,
    object::UID,
};
use iota_sdk_types::{Identifier, ObjectId, StructTag, TypeTag};
use move_core_types::{account_address::AccountAddress, ident_str, identifier::IdentStr};
use serde::{Deserialize, Serialize};

use crate::{
    error::{ExecutionError, ExecutionErrorKind, IotaError},
    object::Object,
};

pub const COIN_JOIN_FUNC_NAME: Identifier = Identifier::from_static("join");

pub const PAY_SPLIT_N_FUNC_NAME: Identifier = Identifier::from_static("divide_and_keep");
pub const PAY_SPLIT_VEC_FUNC_NAME: Identifier = Identifier::from_static("split_vec");

pub const RESOLVED_COIN_STRUCT: (&AccountAddress, &IdentStr, &IdentStr) = (
    &crate::IOTA_FRAMEWORK_ADDRESS,
    ident_str!("coin"),
    ident_str!("Coin"),
);

mod coin_ext {
    pub trait Sealed {}
    impl<T> Sealed for super::Coin<T> {}
}

pub trait CoinExt<T>: Sized + coin_ext::Sealed {
    /// Add balance to this coin, erroring if the new total balance exceeds the
    /// maximum
    fn add(&mut self, balance: Balance<T>) -> Result<(), ExecutionError>;

    // Split amount out of this coin to a new coin.
    // Related coin objects need to be updated in temporary_store to persist the
    // changes, including creating the coin object related to the newly created
    // coin.
    fn split(&mut self, amount: u64, new_coin_id: ObjectId) -> Result<Self, ExecutionError>;

    /// BCS encoding of this coin.
    ///
    /// # Panics
    ///
    /// If the coin does not serialize, which a `UID` and a `u64` cannot fail
    /// to do.
    fn to_bcs_bytes(&self) -> Vec<u8>
    where
        T: Serialize;
}

impl<T> CoinExt<T> for Coin<T> {
    fn add(&mut self, balance: Balance<T>) -> Result<(), ExecutionError> {
        let Some(new_value) = self.balance.value().checked_add(balance.value()) else {
            return Err(ExecutionError::from_kind(
                ExecutionErrorKind::CoinBalanceOverflow,
            ));
        };
        self.balance = Balance::new(new_value);
        Ok(())
    }

    fn split(&mut self, amount: u64, new_coin_id: ObjectId) -> Result<Self, ExecutionError> {
        fp_ensure!(
            self.balance.value >= amount,
            ExecutionError::new_with_source(
                ExecutionErrorKind::InsufficientCoinBalance,
                format!("balance: {} required: {}", self.balance.value, amount)
            )
        );
        self.balance.value -= amount;
        Ok(Coin::new(UID::new(new_coin_id), Balance::new(amount)))
    }

    fn to_bcs_bytes(&self) -> Vec<u8>
    where
        T: Serialize,
    {
        bcs::to_bytes(self).expect("a coin always serializes to BCS")
    }
}

// Rust version of the Move iota::coin::TreasuryCap type
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct TreasuryCap {
    pub id: UID,
    pub total_supply: Supply<()>,
}

impl TreasuryCap {
    /// Create a TreasuryCap from BCS bytes
    pub fn from_bcs_bytes(content: &[u8]) -> Result<Self, IotaError> {
        bcs::from_bytes(content).map_err(|err| IotaError::ObjectDeserialization {
            error: format!("Unable to deserialize TreasuryCap object: {err}"),
        })
    }

    /// Checks if the provided type is `TreasuryCap<T>`, returning the type T if
    /// so.
    pub fn is_treasury_with_coin_type(other: &StructTag) -> Option<&StructTag> {
        if other.is_treasury_cap() {
            match other.type_params().first() {
                Some(TypeTag::Struct(coin_type)) => Some(coin_type),
                _ => None,
            }
        } else {
            None
        }
    }
}

impl TryFrom<Object> for TreasuryCap {
    type Error = IotaError;
    fn try_from(object: Object) -> Result<Self, Self::Error> {
        if let Some(o) = object.data.as_opt_struct() {
            if o.struct_tag().is_treasury_cap() {
                return TreasuryCap::from_bcs_bytes(o.contents());
            }
        }

        Err(IotaError::Type {
            error: format!("Object type is not a TreasuryCap: {object:?}"),
        })
    }
}

// Rust version of the Move iota::coin::CoinMetadata type
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct CoinMetadata {
    pub id: UID,
    /// Number of decimal places the coin uses.
    pub decimals: u8,
    /// Name for the token
    pub name: String,
    /// Symbol for the token
    pub symbol: String,
    /// Description of the token
    pub description: String,
    /// URL for the token logo
    pub icon_url: Option<String>,
}

impl CoinMetadata {
    /// Create a coin from BCS bytes
    pub fn from_bcs_bytes(content: &[u8]) -> Result<Self, IotaError> {
        bcs::from_bytes(content).map_err(|err| IotaError::ObjectDeserialization {
            error: format!("Unable to deserialize CoinMetadata object: {err}"),
        })
    }

    /// Checks if the provided type is `CoinMetadata<T>`, returning the type T
    /// if so.
    pub fn is_coin_metadata_with_coin_type(other: &StructTag) -> Option<&StructTag> {
        if other.is_coin_metadata() {
            match other.type_params().first() {
                Some(TypeTag::Struct(coin_type)) => Some(coin_type),
                _ => None,
            }
        } else {
            None
        }
    }
}

impl TryFrom<Object> for CoinMetadata {
    type Error = IotaError;
    fn try_from(object: Object) -> Result<Self, Self::Error> {
        TryFrom::try_from(&object)
    }
}

impl TryFrom<&Object> for CoinMetadata {
    type Error = IotaError;
    fn try_from(object: &Object) -> Result<Self, Self::Error> {
        if let Some(o) = object.data.as_opt_struct() {
            if o.struct_tag().is_coin_metadata() {
                return CoinMetadata::from_bcs_bytes(o.contents());
            }
        }

        Err(IotaError::Type {
            error: format!("Object type is not a CoinMetadata: {object:?}"),
        })
    }
}
