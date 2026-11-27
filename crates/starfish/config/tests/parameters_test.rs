// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use rstest::rstest;
use starfish_config::{
    COMMITS_PER_FETCH_CEILING, HEADERS_PER_FETCH_CEILING, MAX_HEADERS_OR_SHARDS_PER_BUNDLE,
    Parameters, TRANSACTIONS_PER_FETCH_CEILING,
};

#[test]
#[cfg(not(msim))]
fn parameters_snapshot_matches() {
    let parameters = Parameters::default();
    insta::assert_yaml_snapshot!("parameters", parameters)
}

#[test]
fn operator_config_overrides_defaults() {
    let parameters: starfish_config::Parameters = serde_yaml::from_str(
        r#"
tonic:
  max_concurrent_streams: 128
  max_request_message_size: 4194304
  admission:
    max_header_fetches_per_peer: 5
    max_subscriptions_per_peer: 0
enable_block_stream_reset_on_fast_sync_exit: false
"#,
    )
    .unwrap();
    let defaults = starfish_config::Parameters::default();

    assert_eq!(parameters.tonic.max_concurrent_streams, 128);
    assert_eq!(parameters.tonic.max_request_message_size, 4 << 20);
    assert_eq!(parameters.tonic.admission.max_header_fetches_per_peer, 5);
    // A cap set to `0` disables admission for that group.
    assert_eq!(parameters.tonic.admission.max_subscriptions_per_peer, 0);
    assert!(!parameters.enable_block_stream_reset_on_fast_sync_exit);
    // Unspecified fields keep their defaults, per field rather than per block.
    assert_eq!(
        parameters.tonic.admission.max_transaction_fetches_per_peer,
        defaults.tonic.admission.max_transaction_fetches_per_peer
    );
    assert_eq!(
        parameters.tonic.request_timeout,
        defaults.tonic.request_timeout
    );
    assert_eq!(
        parameters.tonic.keepalive_interval,
        defaults.tonic.keepalive_interval
    );
}

#[test]
fn partial_tonic_config_falls_back_to_defaults() {
    let parameters: starfish_config::Parameters = serde_yaml::from_str(
        r#"
tonic:
  keepalive_interval:
    secs: 5
    nanos: 0
  admission: {}
"#,
    )
    .unwrap();
    let defaults = starfish_config::Parameters::default();

    assert_eq!(
        parameters.tonic.max_concurrent_streams,
        defaults.tonic.max_concurrent_streams
    );
    assert_eq!(
        parameters.tonic.request_timeout,
        defaults.tonic.request_timeout
    );
    assert_eq!(
        parameters.tonic.max_request_message_size,
        defaults.tonic.max_request_message_size
    );
    assert_eq!(
        parameters.tonic.admission.max_subscriptions_per_peer,
        defaults.tonic.admission.max_subscriptions_per_peer
    );
    assert_eq!(
        parameters.tonic.admission.max_header_fetches_per_peer,
        defaults.tonic.admission.max_header_fetches_per_peer
    );
    assert_eq!(
        parameters.tonic.admission.max_transaction_fetches_per_peer,
        defaults.tonic.admission.max_transaction_fetches_per_peer
    );
    assert_eq!(
        parameters.tonic.admission.max_commit_fetches_per_peer,
        defaults.tonic.admission.max_commit_fetches_per_peer
    );
    assert_eq!(
        parameters.tonic.subscribe_request_timeout,
        defaults.tonic.subscribe_request_timeout
    );
}

#[test]
fn validate_accepts_defaults_and_values_at_the_ceilings() {
    Parameters::default().validate().unwrap();
    // No check reads two fields together, so one config covers every ceiling.
    Parameters {
        max_headers_per_bundle: MAX_HEADERS_OR_SHARDS_PER_BUNDLE,
        max_shards_per_bundle: MAX_HEADERS_OR_SHARDS_PER_BUNDLE,
        max_headers_per_header_sync_fetch: HEADERS_PER_FETCH_CEILING,
        max_headers_per_commit_sync_fetch: HEADERS_PER_FETCH_CEILING,
        max_transactions_per_transaction_sync_fetch: TRANSACTIONS_PER_FETCH_CEILING,
        max_transactions_per_commit_sync_fetch: TRANSACTIONS_PER_FETCH_CEILING,
        commit_sync_batch_size: COMMITS_PER_FETCH_CEILING as u32,
        fast_commit_sync_batch_size: COMMITS_PER_FETCH_CEILING as u32,
        ..Default::default()
    }
    .validate()
    .unwrap();
}

/// `field` is the name `validate()` reports for the value `set` changes.
#[rstest]
#[case::zero_max_headers_per_bundle(
    "max_headers_per_bundle",
    |p: &mut Parameters| p.max_headers_per_bundle = 0
)]
#[case::zero_keepalive_interval(
    "tonic.keepalive_interval",
    |p: &mut Parameters| p.tonic.keepalive_interval = Duration::ZERO
)]
// `excessive_message_size` is a pure metrics threshold with no "0 disables
// it" meaning, so a zero would flag every message as excessive.
#[case::zero_excessive_message_size(
    "tonic.excessive_message_size",
    |p: &mut Parameters| p.tonic.excessive_message_size = 0
)]
#[case::max_headers_per_bundle_above_ceiling(
    "max_headers_per_bundle",
    |p: &mut Parameters| p.max_headers_per_bundle = MAX_HEADERS_OR_SHARDS_PER_BUNDLE + 1
)]
#[case::max_shards_per_bundle_above_ceiling(
    "max_shards_per_bundle",
    |p: &mut Parameters| p.max_shards_per_bundle = MAX_HEADERS_OR_SHARDS_PER_BUNDLE + 1
)]
#[case::max_headers_per_header_sync_fetch_above_ceiling(
    "max_headers_per_header_sync_fetch",
    |p: &mut Parameters| p.max_headers_per_header_sync_fetch = HEADERS_PER_FETCH_CEILING + 1
)]
#[case::max_headers_per_commit_sync_fetch_above_ceiling(
    "max_headers_per_commit_sync_fetch",
    |p: &mut Parameters| p.max_headers_per_commit_sync_fetch = HEADERS_PER_FETCH_CEILING + 1
)]
#[case::max_transactions_per_transaction_sync_fetch_above_ceiling(
    "max_transactions_per_transaction_sync_fetch",
    |p: &mut Parameters| {
        p.max_transactions_per_transaction_sync_fetch = TRANSACTIONS_PER_FETCH_CEILING + 1
    }
)]
#[case::max_transactions_per_commit_sync_fetch_above_ceiling(
    "max_transactions_per_commit_sync_fetch",
    |p: &mut Parameters| {
        p.max_transactions_per_commit_sync_fetch = TRANSACTIONS_PER_FETCH_CEILING + 1
    }
)]
#[case::commit_sync_batch_size_above_ceiling(
    "commit_sync_batch_size",
    |p: &mut Parameters| p.commit_sync_batch_size = COMMITS_PER_FETCH_CEILING as u32 + 1
)]
#[case::fast_commit_sync_batch_size_above_ceiling(
    "fast_commit_sync_batch_size",
    |p: &mut Parameters| p.fast_commit_sync_batch_size = COMMITS_PER_FETCH_CEILING as u32 + 1
)]
fn validate_rejects_zero_values_and_values_above_the_ceilings(
    #[case] field: &str,
    #[case] set: fn(&mut Parameters),
) {
    let mut parameters = Parameters::default();
    set(&mut parameters);
    let error = parameters.validate().unwrap_err();
    assert!(error.starts_with(&format!("{field} ")), "{field}: {error}");
}
