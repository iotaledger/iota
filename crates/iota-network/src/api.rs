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
    use std::collections::BTreeSet;

    use prost::Message;
    use prost_types::FileDescriptorSet;

    use super::VALIDATOR_METHOD_PATHS;

    #[test]
    fn test_validator_method_paths() {
        let descriptors = FileDescriptorSet::decode(
            include_bytes!(concat!(env!("OUT_DIR"), "/validator_descriptor_set.bin")).as_slice(),
        )
        .expect("validator descriptor set should decode");
        let mut expected_paths: BTreeSet<String> = [
            "/grpc.health.v1.Health/Check",
            "/grpc.health.v1.Health/Watch",
            "/iota.validator.Validator/Transaction",
            "/iota.validator.Validator/CertifiedTransactionV1",
            "/iota.validator.Validator/SoftBundleCertifiedTransactionsV1",
            "/iota.validator.Validator/SubmitCertificate",
            "/iota.validator.Validator/ObjectInfo",
            "/iota.validator.Validator/TransactionInfo",
            "/iota.validator.Validator/Checkpoint",
            "/iota.validator.Validator/GetSystemStateObject",
            "/iota.validator.Validator/CapabilityNotificationV1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        for file in descriptors.file {
            for service in &file.service {
                for method in &service.method {
                    expected_paths.insert(format!(
                        "/{}.{}/{}",
                        file.package(),
                        service.name(),
                        method.name()
                    ));
                }
            }
        }

        let actual_paths: BTreeSet<_> = VALIDATOR_METHOD_PATHS
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(actual_paths, expected_paths);
    }
}
