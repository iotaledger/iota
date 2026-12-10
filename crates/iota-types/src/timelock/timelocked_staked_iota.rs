// Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_move_types::iota_system::timelocked_staking::TimelockedStakedIota;

use crate::{error::IotaError, object::Object};

impl TryFrom<&Object> for TimelockedStakedIota {
    type Error = IotaError;
    fn try_from(object: &Object) -> Result<Self, Self::Error> {
        if let Some(o) = object.data.as_opt_struct() {
            if o.struct_tag().is_timelocked_staked_iota() {
                return bcs::from_bytes(o.contents()).map_err(|err| IotaError::Type {
                    error: format!("Unable to deserialize TimelockedStakedIota object: {err:?}"),
                });
            }
        }

        Err(IotaError::Type {
            error: format!("Object type is not a TimelockedStakedIota: {object:?}"),
        })
    }
}
