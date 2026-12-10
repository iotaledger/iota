// Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_move_types::iota_framework::coin_manager::CoinManager;

use crate::{error::IotaError, object::Object};

impl TryFrom<Object> for CoinManager<()> {
    type Error = IotaError;
    fn try_from(object: Object) -> Result<Self, Self::Error> {
        if let Some(o) = object.data.as_opt_struct() {
            if o.struct_tag().is_coin_manager() {
                return bcs::from_bytes(o.contents()).map_err(|err| {
                    IotaError::ObjectDeserialization {
                        error: format!("Unable to deserialize CoinManager object: {err}"),
                    }
                });
            }
        }

        Err(IotaError::Type {
            error: format!("Object type is not a CoinManager: {object:?}"),
        })
    }
}
