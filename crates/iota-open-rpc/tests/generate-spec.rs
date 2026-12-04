// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[path = "../src/examples.rs"]
mod examples;
#[path = "../src/json_rpc_spec.rs"]
mod json_rpc_spec;

#[test]
#[cfg_attr(msim, ignore)]
fn test_json_rpc_spec() {
    // If this test breaks and you intended a json rpc schema change, record the fresh schema:
    // cargo -q run --example generate-json-rpc-spec -- record
    json_rpc_spec::assert_matches_recorded_spec(&json_rpc_spec::spec_json());
}
