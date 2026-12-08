// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Builds the JSON-RPC `IotaObjectResponse` / `IotaObjectData` shape from a gRPC
//! object plus the server-rendered `json` (Move contents) and `display` fields,
//! so the CLI's `object` / `objects` `--json` output keeps its historical shape
//! (`type`, `owner`, `previousTransaction`, `content`, `display`, ...).
//!
//! The Move contents come from the server-rendered `json` field: its field
//! *values* follow the gRPC renderer, which is why the type layout is not
//! resolved client-side. The wrapper (ids, versions, type, owner, display) is
//! reproduced exactly.

use std::{collections::BTreeMap, str::FromStr};

use iota_json_rpc_types::{
    DisplayFieldsResponse, IotaObjectData, IotaObjectResponse, IotaParsedData,
    IotaParsedMoveObject,
};
use iota_sdk_types::{Object, ObjectType};
use serde_json::Value;

/// Converts a gRPC [`Display`](iota_grpc_types::v1::object::Display) render into
/// the JSON-RPC [`DisplayFieldsResponse`]. Per-field errors are dropped; only
/// successfully rendered fields are kept, matching the JSON-RPC `data` map.
pub fn display_response_from_proto(
    display: &iota_grpc_types::v1::object::Display,
) -> DisplayFieldsResponse {
    use iota_grpc_types::v1::object::display_field::Result as FieldResult;

    let data: BTreeMap<String, String> = display
        .fields
        .iter()
        .filter_map(|field| match &field.result {
            Some(FieldResult::Value(value)) => Some((field.name.clone(), value.clone())),
            _ => None,
        })
        .collect();

    DisplayFieldsResponse {
        data: if data.is_empty() { None } else { Some(data) },
        error: None,
    }
}

/// Builds the `content` field (`IotaParsedData`) from the server-rendered Move
/// contents. Returns `None` for packages and when the render is absent or does
/// not deserialize into the JSON-RPC shape.
fn parsed_content(object: &Object, content_json: &Option<Value>) -> Option<IotaParsedData> {
    let json = content_json.clone()?;
    let struct_tag = match object.object_type() {
        ObjectType::Struct(tag) => tag,
        _ => return None,
    };
    let fields = serde_json::from_value(json).ok()?;
    Some(IotaParsedData::MoveObject(Box::new(IotaParsedMoveObject {
        struct_tag,
        fields,
    })))
}

/// Builds the JSON-RPC [`IotaObjectData`] for `--json`, combining the object's
/// metadata with the server-rendered `content` and `display`.
pub fn object_data_for_json(
    object: &Object,
    content_json: &Option<Value>,
    display: &Option<DisplayFieldsResponse>,
) -> IotaObjectData {
    let object_ref = object.object_ref();
    let object_type = object_type_string(object)
        .and_then(|s| iota_types::base_types::ObjectType::from_str(&s).ok());

    IotaObjectData {
        object_id: *object_ref.object_id(),
        version: object_ref.version(),
        digest: *object_ref.digest(),
        object_type,
        owner: Some(*object.owner()),
        previous_transaction: Some(object.previous_transaction()),
        storage_rebate: Some(object.storage_rebate()),
        display: display.clone(),
        content: parsed_content(object, content_json),
        bcs: None,
    }
}

/// Wraps [`object_data_for_json`] in an [`IotaObjectResponse`], the shape the
/// `objects` list command serialized for `--json`.
pub fn object_response_for_json(
    object: &Object,
    content_json: &Option<Value>,
    display: &Option<DisplayFieldsResponse>,
) -> IotaObjectResponse {
    IotaObjectResponse {
        data: Some(object_data_for_json(object, content_json, display)),
        error: None,
    }
}

fn object_type_string(object: &Object) -> Option<String> {
    match object.object_type() {
        ObjectType::Struct(tag) => Some(tag.to_string()),
        ObjectType::Package => Some("package".to_string()),
        _ => None,
    }
}
