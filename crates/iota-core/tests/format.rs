// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[path = "../src/format_registry.rs"]
mod format_registry;

#[test]
#[cfg_attr(msim, ignore)]
fn test_format() {
    // If this test breaks and you intended a format change, record the fresh format:
    // cargo -q run --example generate-format -- print > crates/iota-core/tests/staged/iota.yaml
    let registry = format_registry::get_registry()
        .unwrap_or_else(|e| panic!("error generating registry: {}", e.explanation()));
    format_registry::assert_matches_recorded_format(&registry);
}
