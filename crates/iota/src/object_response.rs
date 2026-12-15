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
    IotaParsedMoveObject, IotaRawData, IotaRawMoveObject, IotaRawMovePackage,
};
use iota_sdk_types::{Object, ObjectData, ObjectType};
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
    let json = normalize_move_json_numbers(content_json.clone()?);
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

/// Move has no floating-point type, but the gRPC JSON renderer encodes small
/// integer fields (`u8`/`u16`/`u32`) as JSON numbers that arrive here as floats
/// (for example `5.0`); `u64`/`u128`/`u256` already arrive as decimal strings.
/// Rewrite every whole-valued float back to an integer so the value round-trips
/// into the JSON-RPC `IotaMoveStruct` (whose `u8`/`u16`/`u32` are integers) and
/// is read as an integer by scripts. Without this the untagged `IotaMoveValue`
/// deserializer rejects the float and the whole `content` is dropped.
pub fn normalize_move_json_numbers(value: Value) -> Value {
    match value {
        Value::Number(n) => match n.as_f64() {
            // A float with no integer representation, but a whole value: a Move
            // small integer the renderer widened to `f64`.
            Some(f) if n.as_u64().is_none() && n.as_i64().is_none() && f.fract() == 0.0 => {
                if f >= 0.0 && f <= u64::MAX as f64 {
                    Value::Number((f as u64).into())
                } else if f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                    Value::Number((f as i64).into())
                } else {
                    Value::Number(n)
                }
            }
            _ => Value::Number(n),
        },
        Value::Array(items) => {
            Value::Array(items.into_iter().map(normalize_move_json_numbers).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, normalize_move_json_numbers(v)))
                .collect(),
        ),
        other => other,
    }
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

/// Builds the JSON-RPC [`IotaObjectData`] for `object --bcs --json`, with the
/// raw Move contents in the `bcs` field instead of parsed `content`. Packages
/// are emitted as `IotaRawData::Package` with their module map, type-origin and
/// linkage tables.
pub fn raw_object_data_for_json(object: &Object) -> IotaObjectData {
    let mut data = object_data_for_json(object, &None, &None);
    data.content = None;
    data.bcs = match (object.data(), object.object_type()) {
        (ObjectData::Struct(move_struct), ObjectType::Struct(struct_tag)) => {
            Some(IotaRawData::MoveObject(IotaRawMoveObject {
                struct_tag,
                version: object.object_ref().version().into(),
                bcs_bytes: move_struct.contents().to_vec(),
            }))
        }
        (ObjectData::Package(package), _) => Some(IotaRawData::Package(IotaRawMovePackage::from(
            package.clone(),
        ))),
        _ => None,
    };
    data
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
