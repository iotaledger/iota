// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use iota_grpc_types::{
    field::FieldMaskUtil, read_masks::LIST_DYNAMIC_FIELDS_READ_MASK,
    v1::state_service::ListDynamicFieldsRequest,
};
use iota_macros::sim_test;
use prost_types::FieldMask;

use crate::utils::{
    assert_field_presence, assert_tonic_error, comma_separated_field_mask_to_paths,
    object_id_from_hex, setup_grpc_test,
};

#[sim_test]
async fn list_dynamic_fields_missing_parent() {
    let (_test_cluster, client) = setup_grpc_test(None, None).await;
    let mut state_client = client.state_service_client();

    // Missing parent should return InvalidArgument
    let result = state_client
        .list_dynamic_fields(ListDynamicFieldsRequest::default())
        .await;

    assert_tonic_error(result, tonic::Code::InvalidArgument, "missing parent");
}

#[sim_test]
async fn list_dynamic_fields_readmask_scenarios() {
    let (_test_cluster, client) = setup_grpc_test(Some(1), None).await;
    let mut state_client = client.state_service_client();

    // System state object (0x5) wraps `IotaSystemStateInnerV1` as a dynamic
    // field, so it always has at least one dynamic field after genesis.
    //
    // Each case lists the fields expected present and the fields to ignore
    // (whose presence depends on the field's variant, e.g. `child_id` only
    // appears for dynamic object fields). Fields that are neither expected nor
    // ignored are asserted absent.
    type TestCase<'a> = (&'a str, Option<FieldMask>, Vec<&'a str>, Vec<&'a str>);
    let test_cases: Vec<TestCase> = vec![
        (
            "default readmask",
            None,
            comma_separated_field_mask_to_paths(LIST_DYNAMIC_FIELDS_READ_MASK),
            vec![],
        ),
        (
            "empty readmask",
            Some(FieldMask::from_paths(&[] as &[&str])),
            vec![],
            vec![],
        ),
        (
            "partial readmask (kind only)",
            Some(FieldMask::from_paths(["kind"])),
            vec!["kind"],
            vec![],
        ),
        (
            "json_name requires explicit mask",
            Some(FieldMask::from_paths(["field_id", "json_name"])),
            vec!["field_id", "json_name"],
            vec![],
        ),
        (
            // `*` selects every field that is not gated on explicit naming.
            // `json_name` is rendered from the Move type layout and is pulled in
            // only when named explicitly, so a wildcard must leave it absent.
            "wildcard excludes json_name",
            Some(FieldMask::from_paths(["*"])),
            vec!["parent", "field_id", "kind", "name", "value"],
            // Variant-dependent fields: present for some dynamic fields but not
            // others. The point of this case is that `json_name` is absent.
            vec!["value_type", "child_id", "child_object", "field_object"],
        ),
        (
            // `field_object.json` alongside a decoded field (`name`) exercises
            // the path that resolves the `Field<Name, Value>` layout once and
            // reuses it to render the wrapper object's own json.
            "field_object json with a decoded field",
            Some(FieldMask::from_paths([
                "field_id",
                "name",
                "field_object.json",
            ])),
            vec!["field_id", "name", "field_object.json"],
            vec![],
        ),
    ];

    for (scenario, mask, expected_paths, ignored_paths) in test_cases {
        let mut request =
            ListDynamicFieldsRequest::default().with_parent(object_id_from_hex("0x5"));
        if let Some(mask) = mask {
            request = request.with_read_mask(mask);
        }

        let response = state_client
            .list_dynamic_fields(request)
            .await
            .unwrap()
            .into_inner();

        assert!(
            !response.dynamic_fields.is_empty(),
            "{scenario}: system state object should have at least one dynamic field"
        );

        for (idx, field) in response.dynamic_fields.iter().enumerate() {
            assert_field_presence(
                field,
                &expected_paths,
                &ignored_paths,
                &format!("{scenario} (field {idx})"),
            );
        }
    }
}

#[sim_test]
async fn list_dynamic_fields_no_fields() {
    let (_test_cluster, client) = setup_grpc_test(Some(1), None).await;
    let mut state_client = client.state_service_client();

    // Clock object (0x6) has no dynamic fields
    let request = ListDynamicFieldsRequest::default().with_parent(object_id_from_hex("0x6"));

    let response = state_client
        .list_dynamic_fields(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(
        response.dynamic_fields.len(),
        0,
        "Clock object should have no dynamic fields"
    );
    assert!(
        response.next_page_token.is_none(),
        "Should have no next page token when there are no results"
    );
}

#[sim_test]
async fn list_dynamic_fields_with_page_size() {
    let (_test_cluster, client) = setup_grpc_test(Some(1), None).await;
    let mut state_client = client.state_service_client();

    let request = ListDynamicFieldsRequest::default()
        .with_parent(object_id_from_hex("0x5"))
        .with_page_size(1);

    let response = state_client
        .list_dynamic_fields(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(
        response.dynamic_fields.len(),
        1,
        "Should return exactly 1 dynamic field, got {}",
        response.dynamic_fields.len()
    );
}

#[sim_test]
async fn list_dynamic_fields_invalid_readmask() {
    let (_test_cluster, client) = setup_grpc_test(Some(1), None).await;
    let mut state_client = client.state_service_client();

    // Invalid field path in read mask should return InvalidArgument
    let request = ListDynamicFieldsRequest::default()
        .with_parent(object_id_from_hex("0x5"))
        .with_read_mask(FieldMask::from_paths(["nonexistent_field"]));

    let result = state_client.list_dynamic_fields(request).await;

    assert_tonic_error(
        result,
        tonic::Code::InvalidArgument,
        "invalid read mask field",
    );
}
