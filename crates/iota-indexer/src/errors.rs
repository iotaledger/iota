// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::error::FastCryptoError;
use iota_data_ingestion_core::IngestionError;
use iota_grpc_types::{google::rpc::RetryInfo, prost::Message, prost_types};
use iota_json_rpc::error::simulation_gas_limit_reached_error;
use iota_json_rpc_api::internal_error;
use iota_json_rpc_types::{DataPrunedErrorData, IotaObjectResponseError};
use iota_names::error::IotaNamesError;
use iota_sdk_types::{ObjectId, Version};
use iota_types::{
    base_types::ObjectIdParseError,
    error::{IotaError, UserInputError},
    iota_sdk_types_conversions::SdkTypeConversionError,
};
use jsonrpsee::{
    core::ClientError as RpcError,
    types::{
        ErrorObjectOwned,
        error::{ErrorCode, INTERNAL_ERROR_CODE},
    },
};
use thiserror::Error;

use crate::pruning::oldest_available_checkpoint::OldestAvailableCheckpoint;

#[derive(Debug, Error)]
pub struct DataDownloadError {
    pub error: IndexerError,
    pub next_checkpoint_sequence_number: u64,
}

impl std::fmt::Display for DataDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "next_checkpoint_seq: {}, error: {}",
            self.next_checkpoint_sequence_number, self.error
        )
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IndexerError {
    #[error("Stream closed unexpectedly with error: `{0}`")]
    ChannelClosed(String),

    #[error("Indexer failed to convert timestamp to DateTime with error: `{0}`")]
    DateTimeParsing(String),

    #[error("Indexer failed to deserialize event from events table with error: `{0}`")]
    EventDeserialization(String),

    #[error(
        "Fullnode returns unexpected responses, which may block indexers from proceeding, with error: `{0}`"
    )]
    UnexpectedFullnodeResponse(String),

    #[error("Indexer failed to transform data with error: `{0}`")]
    DataTransformation(String),

    #[error("Indexer failed to read fullnode with error: `{0}`")]
    FullNodeReading(String),

    #[error("Indexer failed to convert structs to diesel Insertable with error: `{0}`")]
    InsertableParsing(String),

    #[error("Indexer failed to build JsonRpcServer with error: `{0}`")]
    JsonRpcServer(#[from] iota_json_rpc::error::Error),

    #[error("Indexer failed to find object mutations, which should never happen.")]
    ObjectMutationNotAvailable,

    #[error("Indexer failed to build PG connection pool")]
    PgConnectionPoolInit,

    #[error("Indexer failed to get a pool connection from PG connection pool")]
    PgPoolConnection,

    #[error("Indexer failed to read PostgresDB")]
    PostgresRead,

    #[error("Indexer failed to reset PostgresDB")]
    PostgresReset,

    #[error("Indexer failed to commit changes to PostgresDB")]
    PostgresWrite,

    #[error("Indexer failed to execute a PostgresDB query")]
    Postgres(#[from] diesel::result::Error),

    #[error("Indexer failed to assign TX global order")]
    PostgresUniqueTxGlobalOrderViolation,

    #[error("Indexer failed to initialize fullnode Http client with error: `{0}`")]
    HttpClientInit(String),

    #[error("Indexer failed to serialize/deserialize with error: `{0}`")]
    Serde(String),

    #[error("Indexer error related to dynamic field: `{0}`")]
    DynamicField(String),

    #[error("Indexer does not support the feature with error: `{0}`")]
    NotSupported(String),

    #[error("Indexer read corrupted/incompatible data from persistent storage: `{0}`")]
    PersistentStorageDataCorruption(String),

    #[error("Indexer generic error: `{0}`")]
    Generic(String),

    #[error("Indexer failed to resolve object to move struct with error: `{0}`")]
    ResolveMoveStruct(String),

    #[error(transparent)]
    Uncategorized(#[from] anyhow::Error),

    #[error(transparent)]
    ObjectIdParse(#[from] ObjectIdParseError),

    #[error("Invalid transaction digest with error: `{0}`")]
    InvalidTransactionDigest(String),

    #[error(transparent)]
    Iota(#[from] IotaError),

    #[error(transparent)]
    Bcs(#[from] bcs::Error),

    #[error("Invalid argument with error: `{0}`")]
    InvalidArgument(String),

    #[error(transparent)]
    UserInput(#[from] UserInputError),

    #[error("Indexer failed to resolve module with error: `{0}`")]
    ModuleResolution(String),

    #[error(transparent)]
    ObjectResponse(#[from] IotaObjectResponseError),

    #[error(transparent)]
    FastCrypto(#[from] FastCryptoError),

    #[error("`{0}`: `{1}`")]
    ErrorWithContext(String, Box<IndexerError>),

    #[error("Indexer failed to send item to channel with error: `{0}`")]
    MpscChannel(String),

    #[error("Failed to process checkpoint(s): `{0}`")]
    CheckpointProcessing(String),

    #[error(transparent)]
    Ingestion(#[from] IngestionError),

    #[error(transparent)]
    IotaNames(#[from] IotaNamesError),

    #[error("Inconsistent migration records: {0}")]
    DbMigration(String),

    #[error("Transaction dependencies have not been indexed")]
    TransactionDependenciesNotIndexed,

    #[error("historical fallback object not found: id {object_id}, version {version}")]
    HistoricalFallbackObjectNotFound {
        object_id: ObjectId,
        version: Version,
    },
    #[error("historical fallback storage error: {0}")]
    HistoricalFallbackStorageError(String),

    #[error("historical fallback response too large: {size} bytes received, limit is {max} bytes")]
    HistoricalFallbackResponseTooLarge { size: u64, max: u64 },

    #[error("historical fallback input error: {0}")]
    HistoricalFallbackInput(String),

    #[error("Missing data due to pruning: `{message}`")]
    DataPruned {
        message: String,
        /// The oldest checkpoint the request could have found data in.
        ///
        /// Anything before it has been pruned and is no longer served.
        oldest_available_checkpoint: OldestAvailableCheckpoint,
    },

    #[error("grpc error: `{0}`")]
    Grpc(String),

    /// The fullnode refused the request for now, and the client can retry it
    /// later. The fullnode gives `retry_after_secs` only when it refuses a
    /// simulation over its simulation gas limit.
    #[error("{message}")]
    ServerIsBusy {
        message: String,
        retry_after_secs: Option<u64>,
    },

    #[error(transparent)]
    SdkTypeConversion(#[from] SdkTypeConversionError),

    #[error(transparent)]
    IdentifierParse(#[from] iota_sdk_types::TypeParseError),

    #[error("failed to restore from formal snapshot: {0}")]
    Restore(String),
}

pub type IndexerResult<T> = Result<T, IndexerError>;

pub trait Context<T> {
    fn context(self, context: &str) -> Result<T, IndexerError>;
}

impl<T> Context<T> for Result<T, IndexerError> {
    fn context(self, context: &str) -> Result<T, IndexerError> {
        self.map_err(|e| IndexerError::ErrorWithContext(context.to_string(), Box::new(e)))
    }
}

impl From<IndexerError> for RpcError {
    fn from(e: IndexerError) -> Self {
        RpcError::Call(e.into())
    }
}

impl From<IndexerError> for ErrorObjectOwned {
    fn from(value: IndexerError) -> Self {
        if let IndexerError::DataPruned {
            oldest_available_checkpoint,
            ..
        } = &value
        {
            return ErrorObjectOwned::owned(
                INTERNAL_ERROR_CODE,
                value.to_string(),
                Some(DataPrunedErrorData::new(
                    (*oldest_available_checkpoint).into(),
                )),
            );
        }

        if let IndexerError::ServerIsBusy {
            message,
            retry_after_secs,
        } = value
        {
            return match retry_after_secs {
                Some(retry_after_secs) => {
                    simulation_gas_limit_reached_error(message, retry_after_secs)
                }
                None => {
                    ErrorObjectOwned::owned(ErrorCode::ServerIsBusy.code(), message, None::<()>)
                }
            };
        }

        internal_error(value)
    }
}

impl From<tokio::task::JoinError> for IndexerError {
    fn from(value: tokio::task::JoinError) -> Self {
        IndexerError::Uncategorized(anyhow::Error::from(value))
    }
}

impl From<reqwest::Error> for IndexerError {
    fn from(err: reqwest::Error) -> Self {
        IndexerError::Generic(format!("Reqwest error: {err}"))
    }
}

impl From<url::ParseError> for IndexerError {
    fn from(err: url::ParseError) -> Self {
        IndexerError::Generic(format!("URL parse error: {err}"))
    }
}

impl From<iota_grpc_client::GrpcError> for IndexerError {
    /// A refusal of the fullnode stays a refusal, which its caller can retry.
    fn from(err: iota_grpc_client::GrpcError) -> Self {
        match &err {
            iota_grpc_client::GrpcError::Server(status)
                if tonic::Code::from(status.code) == tonic::Code::ResourceExhausted =>
            {
                IndexerError::ServerIsBusy {
                    message: status.message.clone(),
                    retry_after_secs: retry_after_secs(&status.details),
                }
            }
            iota_grpc_client::GrpcError::Grpc(status)
                if status.code() == tonic::Code::ResourceExhausted =>
            {
                let details = iota_grpc_client::RpcStatus::decode(status.details())
                    .map(|status| status.details)
                    .unwrap_or_default();
                IndexerError::ServerIsBusy {
                    message: status.message().to_string(),
                    retry_after_secs: retry_after_secs(&details),
                }
            }
            _ => IndexerError::Grpc(err.to_string()),
        }
    }
}

/// The wait in whole seconds that a `RetryInfo` among the `details` of a gRPC
/// status gives, if one does.
fn retry_after_secs(details: &[prost_types::Any]) -> Option<u64> {
    let retry_info = details
        .iter()
        .find_map(|detail| detail.to_msg::<RetryInfo>().ok())?;
    Some(u64::try_from(retry_info.retry_delay?.seconds).unwrap_or(0))
}

impl From<iota_grpc_types::proto::TryFromProtoError> for IndexerError {
    fn from(err: iota_grpc_types::proto::TryFromProtoError) -> Self {
        IndexerError::Grpc(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use jsonrpsee::types::error::INTERNAL_ERROR_CODE;

    use super::*;

    /// A refusal of the fullnode reaches an RPC client as `ServerIsBusy` with
    /// the message of the fullnode, and other gRPC errors stay internal.
    #[test]
    fn a_refusal_of_the_fullnode_reaches_the_client_as_a_refusal() {
        for err in [
            iota_grpc_client::GrpcError::Grpc(Box::new(tonic::Status::resource_exhausted(
                "Too many requests",
            ))),
            iota_grpc_client::GrpcError::Server(iota_grpc_client::RpcStatus::new(
                tonic::Code::ResourceExhausted,
                "Too many requests",
            )),
        ] {
            let object: ErrorObjectOwned = IndexerError::from(err).into();
            assert_eq!(object.code(), ErrorCode::ServerIsBusy.code());
            assert_eq!(object.message(), "Too many requests");
            assert!(object.data().is_none(), "{object:?}");
        }
        let object: ErrorObjectOwned = IndexerError::from(iota_grpc_client::GrpcError::Grpc(
            Box::new(tonic::Status::unavailable("down")),
        ))
        .into();
        assert_eq!(object.code(), INTERNAL_ERROR_CODE);
    }

    /// A refusal of the simulation gas limit reaches an RPC client with the
    /// data that the JSON-RPC of the fullnode gives with it. The statuses are
    /// built as the gRPC server of the fullnode builds them from a
    /// `SimulationGasRefusal`: `RESOURCE_EXHAUSTED` with a `RetryInfo` detail.
    #[test]
    fn a_gas_refusal_of_the_fullnode_reaches_the_client_with_its_reason_and_retry_time() {
        const MESSAGE: &str = "simulation gas limit reached, retry in 42s, or earlier if \
                               simulations that share this gas balance are still running";
        let mut retry_info = RetryInfo::default();
        retry_info.retry_delay = Some(prost_types::Duration {
            seconds: 42,
            nanos: 0,
        });
        let mut status = iota_grpc_client::RpcStatus::new(tonic::Code::ResourceExhausted, MESSAGE);
        status.details = vec![prost_types::Any::from_msg(&retry_info).unwrap()];
        let whole_call = tonic::Status::with_details(
            tonic::Code::ResourceExhausted,
            MESSAGE,
            status.encode_to_vec().into(),
        );
        for err in [
            iota_grpc_client::GrpcError::Grpc(Box::new(whole_call)),
            iota_grpc_client::GrpcError::Server(status),
        ] {
            let object: ErrorObjectOwned = IndexerError::from(err).into();
            assert_eq!(object.code(), ErrorCode::ServerIsBusy.code());
            assert_eq!(object.message(), MESSAGE);
            let data = object.data().expect("a gas refusal carries data");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(data.get()).unwrap(),
                serde_json::json!({
                    "reason": "simulation_gas_limit_reached",
                    "retry_after_secs": 42,
                })
            );
        }
    }

    /// A database failure reaches an RPC client as a fixed message, while the
    /// wrapped diesel error keeps its detail for server-side logs.
    #[test]
    fn postgres_errors_do_not_disclose_detail_to_rpc_clients() {
        let detail = "column objects.serialized_object does not exist";
        let error = IndexerError::Postgres(diesel::result::Error::QueryBuilderError(detail.into()));
        assert!(format!("{error:?}").contains(detail));

        let object: ErrorObjectOwned = error.into();
        assert_eq!(object.code(), INTERNAL_ERROR_CODE);
        assert_eq!(
            object.message(),
            "Indexer failed to execute a PostgresDB query"
        );

        let object: ErrorObjectOwned = IndexerError::PostgresRead.into();
        assert_eq!(object.code(), INTERNAL_ERROR_CODE);
        assert_eq!(object.message(), "Indexer failed to read PostgresDB");
    }
}
