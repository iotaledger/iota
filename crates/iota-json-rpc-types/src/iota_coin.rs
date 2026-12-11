// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::string::FromUtf8Error;

use iota_sdk_move_types::iota_framework::{
    balance::Supply, coin::CoinMetadata, coin_manager::ImmutableCoinMetadata,
};
use iota_sdk_types::{ObjectDigest, ObjectId, ObjectReference, TransactionDigest, Version};
use iota_types::{error::IotaError, messages_checkpoint::CheckpointSequenceNumber, object::Object};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};

use crate::{
    OwnedObjectCursor, Page,
    iota_primitives::{
        Base58 as Base58Schema, ObjectId as ObjectIdSchema,
        SequenceNumberString as SequenceNumberStringSchema,
    },
};

pub type CoinPage = Page<Coin, OwnedObjectCursor>;

#[serde_as]
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "Supply")]
pub struct IotaSupply {
    #[serde_as(as = "DisplayFromStr")]
    #[schemars(with = "String")]
    pub value: u64,
}

impl From<Supply<()>> for IotaSupply {
    fn from(supply: Supply<()>) -> Self {
        Self {
            value: supply.value,
        }
    }
}

impl From<IotaSupply> for Supply<()> {
    fn from(schema: IotaSupply) -> Self {
        Self::new(schema.value)
    }
}

#[serde_as]
#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Balance {
    pub coin_type: String,
    pub coin_object_count: usize,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub total_balance: u128,
}

impl Balance {
    pub fn zero(coin_type: String) -> Self {
        Self {
            coin_type,
            coin_object_count: 0,
            total_balance: 0,
        }
    }
}

#[serde_as]
#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Coin {
    pub coin_type: String,
    #[serde_as(as = "ObjectIdSchema")]
    #[schemars(with = "ObjectIdSchema")]
    pub coin_object_id: ObjectId,
    #[serde_as(as = "SequenceNumberStringSchema")]
    #[schemars(with = "SequenceNumberStringSchema")]
    pub version: Version,
    #[serde_as(as = "Base58Schema")]
    #[schemars(with = "Base58Schema")]
    pub digest: ObjectDigest,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub balance: u64,
    #[serde_as(as = "Base58Schema")]
    #[schemars(with = "Base58Schema")]
    pub previous_transaction: TransactionDigest,
}

impl Coin {
    pub fn object_ref(&self) -> ObjectReference {
        ObjectReference::new(self.coin_object_id, self.version, self.digest)
    }
}

#[serde_as]
#[derive(Serialize, Deserialize, Debug, JsonSchema, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IotaCoinMetadata {
    /// Number of decimal places the coin uses.
    pub decimals: u8,
    /// Name for the token
    pub name: String,
    /// Symbol for the token
    pub symbol: String,
    /// Description of the token
    pub description: String,
    /// URL for the token logo
    pub icon_url: Option<String>,
    /// Object id for the CoinMetadata object
    #[serde_as(as = "Option<ObjectIdSchema>")]
    #[schemars(with = "Option<ObjectIdSchema>")]
    pub id: Option<ObjectId>,
}

impl TryFrom<Object> for IotaCoinMetadata {
    type Error = IotaError;
    fn try_from(object: Object) -> Result<Self, Self::Error> {
        let metadata: CoinMetadata<()> = object.try_into()?;
        metadata.try_into()
    }
}

impl TryFrom<CoinMetadata<()>> for IotaCoinMetadata {
    type Error = IotaError;
    fn try_from(metadata: CoinMetadata<()>) -> Result<Self, Self::Error> {
        let CoinMetadata {
            decimals,
            name,
            symbol,
            description,
            icon_url,
            id,
            ..
        } = metadata;
        let not_utf8 = |field: &str, err: FromUtf8Error| IotaError::ObjectDeserialization {
            error: format!("CoinMetadata {field} is not UTF-8: {err}"),
        };
        Ok(Self {
            id: Some(*id.object_id()),
            decimals,
            name: String::try_from(name).map_err(|err| not_utf8("name", err))?,
            symbol: String::try_from(symbol).map_err(|err| not_utf8("symbol", err))?,
            description: String::try_from(description)
                .map_err(|err| not_utf8("description", err))?,
            icon_url: icon_url
                .map(String::try_from)
                .transpose()
                .map_err(|err| not_utf8("icon_url", err))?,
        })
    }
}

impl TryFrom<ImmutableCoinMetadata<()>> for IotaCoinMetadata {
    type Error = IotaError;
    fn try_from(metadata: ImmutableCoinMetadata<()>) -> Result<Self, Self::Error> {
        let ImmutableCoinMetadata {
            decimals,
            name,
            symbol,
            description,
            icon_url,
            ..
        } = metadata;
        let not_utf8 = |field: &str, err: FromUtf8Error| IotaError::ObjectDeserialization {
            error: format!("ImmutableCoinMetadata {field} is not UTF-8: {err}"),
        };
        Ok(Self {
            id: None,
            decimals,
            name: String::try_from(name).map_err(|err| not_utf8("name", err))?,
            symbol: String::try_from(symbol).map_err(|err| not_utf8("symbol", err))?,
            description: String::try_from(description)
                .map_err(|err| not_utf8("description", err))?,
            icon_url: icon_url
                .map(String::try_from)
                .transpose()
                .map_err(|err| not_utf8("icon_url", err))?,
        })
    }
}

/// Provides a summary of the circulating IOTA supply.
#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IotaCirculatingSupply {
    /// Circulating supply in NANOS at the given timestamp.
    pub value: u64,
    /// Percentage of total supply that is currently circulating (range: 0.0 to
    /// 1.0).
    pub circulating_supply_percentage: f64,
    /// Timestamp (UTC) when the circulating supply was calculated.
    pub at_checkpoint: CheckpointSequenceNumber,
}

#[cfg(test)]
mod tests {
    use iota_sdk_move_types::{
        iota_framework::{
            coin::CoinMetadata, coin_manager::ImmutableCoinMetadata, object::UID, url::Url,
        },
        move_stdlib::{ascii, string},
    };
    use iota_sdk_types::ObjectId;

    use super::IotaCoinMetadata;

    fn coin_metadata(name: Vec<u8>) -> CoinMetadata<()> {
        CoinMetadata::new(
            UID::new(ObjectId::ZERO),
            6,
            string::String::new(name),
            ascii::String::new(b"TST".to_vec()),
            string::String::new(b"a test coin".to_vec()),
            Some(Url::try_from_ascii("https://example.com/icon.png").unwrap()),
        )
    }

    #[test]
    fn coin_metadata_fields_convert() {
        let metadata = IotaCoinMetadata::try_from(coin_metadata(b"Test".to_vec())).unwrap();
        assert_eq!(metadata.id, Some(ObjectId::ZERO));
        assert_eq!(metadata.decimals, 6);
        assert_eq!(metadata.name, "Test");
        assert_eq!(metadata.symbol, "TST");
        assert_eq!(metadata.description, "a test coin");
        assert_eq!(
            metadata.icon_url.as_deref(),
            Some("https://example.com/icon.png")
        );
    }

    #[test]
    fn coin_metadata_non_utf8_name_is_an_error() {
        let err = IotaCoinMetadata::try_from(coin_metadata(vec![0xff])).unwrap_err();
        assert!(
            err.to_string().contains("CoinMetadata name is not UTF-8"),
            "{err}"
        );
    }

    fn immutable_coin_metadata(name: Vec<u8>) -> ImmutableCoinMetadata<()> {
        ImmutableCoinMetadata::new(
            6,
            string::String::new(name),
            ascii::String::new(b"TST".to_vec()),
            string::String::new(b"a test coin".to_vec()),
            Some(Url::try_from_ascii("https://example.com/icon.png").unwrap()),
        )
    }

    #[test]
    fn immutable_coin_metadata_fields_convert() {
        let metadata =
            IotaCoinMetadata::try_from(immutable_coin_metadata(b"Test".to_vec())).unwrap();
        assert_eq!(metadata.id, None);
        assert_eq!(metadata.decimals, 6);
        assert_eq!(metadata.name, "Test");
        assert_eq!(metadata.symbol, "TST");
        assert_eq!(metadata.description, "a test coin");
        assert_eq!(
            metadata.icon_url.as_deref(),
            Some("https://example.com/icon.png")
        );
    }

    #[test]
    fn immutable_coin_metadata_non_utf8_name_is_an_error() {
        let err = IotaCoinMetadata::try_from(immutable_coin_metadata(vec![0xff])).unwrap_err();
        assert!(
            err.to_string()
                .contains("ImmutableCoinMetadata name is not UTF-8"),
            "{err}"
        );
    }
}
