// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_move_types::iota_system::staking_pool::StakedIota;
use iota_sdk_types::Identifier;

use crate::{error::IotaError, object::Object};

pub const ADD_STAKE_MUL_COIN_FUN_NAME: Identifier =
    Identifier::from_static("request_add_stake_mul_coin");
pub const ADD_STAKE_FUN_NAME: Identifier = Identifier::from_static("request_add_stake");
pub const WITHDRAW_STAKE_FUN_NAME: Identifier = Identifier::from_static("request_withdraw_stake");

impl TryFrom<&Object> for StakedIota {
    type Error = IotaError;
    fn try_from(object: &Object) -> Result<Self, Self::Error> {
        if let Some(o) = object.data.as_opt_struct() {
            if o.struct_tag().is_staked_iota() {
                return bcs::from_bytes(o.contents()).map_err(|err| IotaError::Type {
                    error: format!("Unable to deserialize StakedIota object: {err:?}"),
                });
            }
        }

        Err(IotaError::Type {
            error: format!("Object type is not a StakedIota: {object:?}"),
        })
    }
}
