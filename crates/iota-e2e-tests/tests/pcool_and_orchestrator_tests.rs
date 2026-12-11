// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

// Skip-effect-certification futures plus the msim scheduler layers push
// rustc's monomorphization query depth past the default 128 in this test
// binary. See the same attribute in `iota-json-rpc/src/lib.rs` for the
// underlying explanation.
#![recursion_limit = "256"]

mod attestation_tests;
mod pcool_post_consensus_validation_tests;
mod pcool_synced_checkpoint_tests;
mod pcool_transaction_flow_tests;
mod transaction_orchestrator_tests;
