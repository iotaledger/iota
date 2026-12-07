// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_sdk_types::Identifier;

pub const BALANCE_CREATE_REWARDS_FUNCTION_NAME: Identifier =
    Identifier::from_static("create_staking_rewards");
pub const BALANCE_DESTROY_REBATES_FUNCTION_NAME: Identifier =
    Identifier::from_static("destroy_storage_rebates");
