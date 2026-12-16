// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

mod validator {
    include!(concat!(env!("OUT_DIR"), "/iota.validator.Validator.rs"));
}

pub use validator::{
    validator_client::ValidatorClient,
    validator_server::{Validator, ValidatorServer},
};

include!(concat!(env!("OUT_DIR"), "/validator_method_paths.rs"));

mod validator_v2 {
    tonic::include_proto!("iota.validator.v2");
}

pub use validator_v2::{
    ExecutedStatus, ExpiredStatus, GetTxStatusRequest, HealthCheckRequest, HealthCheckResponse,
    NotifyCapabilitiesRequest, NotifyCapabilitiesResponse, RejectedStatus, StatusDetail,
    SubmitTxRequest, SubmittedStatus, TimedOutStatus, TxDigest, TxStatus, TxStatusQuery,
    status_detail,
    validator_v2_client::ValidatorV2Client,
    validator_v2_server::{ValidatorV2, ValidatorV2Server},
};

mod validator_peer {
    tonic::include_proto!("iota.validator.peer");
}

pub use validator_peer::{
    GetCheckpointRequest, GetCheckpointResponse,
    validator_peer_client::ValidatorPeerClient,
    validator_peer_server::{ValidatorPeer, ValidatorPeerServer},
};

#[cfg(test)]
mod tests {
    use super::{
        VALIDATOR_METHOD_PATHS, validator::validator_server, validator_peer::validator_peer_server,
        validator_v2::validator_v2_server,
    };

    #[test]
    fn method_paths_match_the_routes_tonic_serves() {
        for path in [
            format!("/{}/Transaction", validator_server::SERVICE_NAME),
            format!("/{}/SubmitTx", validator_v2_server::SERVICE_NAME),
            format!("/{}/GetCheckpoint", validator_peer_server::SERVICE_NAME),
            "/grpc.health.v1.Health/Watch".to_owned(),
        ] {
            assert!(
                VALIDATOR_METHOD_PATHS.contains(&path.as_str()),
                "missing {path}"
            );
        }
    }
}
