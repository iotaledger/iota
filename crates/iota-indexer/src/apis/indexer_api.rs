// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use async_trait::async_trait;
use iota_json_rpc::{IotaRpcModule, error::IotaRpcInputError};
use iota_json_rpc_api::{IndexerApiServer, cap_page_limit, error_object_from_rpc, internal_error};
use iota_json_rpc_types::{
    DynamicFieldPage, EventFilter, EventPage, IotaNameRecord, IotaObjectData, IotaObjectDataFilter,
    IotaObjectDataOptions, IotaObjectResponse, IotaObjectResponseError, IotaObjectResponseQuery,
    IotaTransactionBlockResponseQuery, IotaTransactionBlockResponseQueryV2, ObjectsPage,
    OwnedObjectCursor, Page, SmartAccountsPage, TransactionBlocksPage,
};
use iota_names::{
    IotaNamesNft, NameRegistration,
    config::{IotaNamesConfig, IotaNamesConfigExt},
    error::IotaNamesError,
    name::Name,
    registry::NameRecord,
};
use iota_open_rpc::Module;
use iota_sdk_move_types::iota_framework::dynamic_field::Field;
use iota_sdk_types::{Address, Digest, ObjectId, TransactionDigest, TypeTag};
use iota_types::{dynamic_field::DynamicFieldName, event::EventID, object::ObjectRead};
use jsonrpsee::{
    RpcModule,
    core::{RpcResult, client::Error as RpcClientError},
};
use tap::TapFallible;

use crate::{apis::common, errors::IndexerError, read::IndexerReader};

pub(crate) struct IndexerApi {
    inner: IndexerReader,
    iota_names_config: IotaNamesConfig,
}

impl IndexerApi {
    pub fn new(inner: IndexerReader, iota_names_config: IotaNamesConfig) -> Self {
        Self {
            inner,
            iota_names_config,
        }
    }

    async fn get_owned_objects_internal(
        &self,
        address: Address,
        query: Option<IotaObjectResponseQuery>,
        cursor: Option<OwnedObjectCursor>,
        limit: usize,
    ) -> RpcResult<ObjectsPage> {
        let IotaObjectResponseQuery { filter, options } = query.unwrap_or_default();
        if let Some(filter) = &filter {
            filter.check_size().map_err(|e| {
                IotaRpcInputError::GenericInvalid(format!("invalid object filter: {e}"))
            })?;
        }
        let options = options.unwrap_or_default();
        let objects = self
            .inner
            .get_owned_objects_in_blocking_task(
                address,
                filter,
                cursor.map(common::resolve_object_id_cursor).transpose()?,
                limit + 1,
            )
            .await?;

        let mut object_futures = vec![];
        for object in objects {
            let package_resolver = self.inner.package_resolver().clone();
            object_futures.push(tokio::task::spawn(async move {
                object.try_into_object_read(&package_resolver).await
            }));
        }
        let mut objects = futures::future::try_join_all(object_futures)
            .await
            .map_err(|e| {
                tracing::error!("error joining object read futures.");
                RpcClientError::Custom(format!("Error joining object read futures. {e}"))
            })
            .map_err(error_object_from_rpc)?
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .tap_err(|e| tracing::error!("error converting object to object read: {e}"))?;
        let has_next_page = objects.len() > limit;
        objects.truncate(limit);

        let next_cursor = objects
            .last()
            .map(|o_read| OwnedObjectCursor::from_object_id(o_read.object_id()));
        let construct_response_tasks = objects.into_iter().map(|object| {
            tokio::task::spawn(construct_object_response(
                object,
                self.inner.clone(),
                options.clone(),
            ))
        });
        let data = futures::future::try_join_all(construct_response_tasks)
            .await
            .map_err(internal_error)?
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_err(internal_error)?;

        Ok(Page {
            data,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: None,
        })
    }

    async fn get_dynamic_field_object(
        &self,
        parent_object_id: ObjectId,
        name: DynamicFieldName,
        options: Option<IotaObjectDataOptions>,
    ) -> RpcResult<IotaObjectResponse> {
        let name_bcs_value = self.inner.bcs_name_from_dynamic_field_name(&name).await?;

        // Try as Dynamic Field
        let id = iota_types::dynamic_field::derive_dynamic_field_id(
            parent_object_id,
            &name.type_tag,
            &name_bcs_value,
        )
        .map_err(internal_error)?;

        let options = options.unwrap_or_default();

        match self.inner.get_object_read_in_blocking_task(id).await? {
            ObjectRead::NotExists(_) | ObjectRead::Deleted(_) => {}
            ObjectRead::Exists(object_ref, o, layout) => {
                return Ok(IotaObjectResponse::new_with_data(
                    IotaObjectData::new(object_ref, o, layout, &options, None)
                        .map_err(internal_error)?,
                ));
            }
        }

        // Try as Dynamic Field Object
        let dynamic_object_field_struct =
            iota_types::dynamic_field::DynamicFieldInfo::dynamic_object_field_wrapper(
                name.type_tag,
            );
        let dynamic_object_field_type = TypeTag::Struct(Box::new(dynamic_object_field_struct));
        let dynamic_object_field_id = iota_types::dynamic_field::derive_dynamic_field_id(
            parent_object_id,
            &dynamic_object_field_type,
            &name_bcs_value,
        )
        .map_err(internal_error)?;

        match self
            .inner
            .get_object_read_in_blocking_task(dynamic_object_field_id)
            .await?
        {
            ObjectRead::NotExists(_) | ObjectRead::Deleted(_) => {}
            ObjectRead::Exists(object_ref, o, layout) => {
                return Ok(IotaObjectResponse::new_with_data(
                    IotaObjectData::new(object_ref, o, layout, &options, None)
                        .map_err(internal_error)?,
                ));
            }
        }

        Ok(IotaObjectResponse::new_with_error(
            IotaObjectResponseError::DynamicFieldNotFound { parent_object_id },
        ))
    }
}

async fn construct_object_response(
    obj: ObjectRead,
    reader: IndexerReader,
    options: IotaObjectDataOptions,
) -> anyhow::Result<IotaObjectResponse> {
    match obj {
        ObjectRead::NotExists(id) => Ok(IotaObjectResponse::new_with_error(
            IotaObjectResponseError::NotExists { object_id: id },
        )),
        ObjectRead::Exists(object_ref, o, layout) => {
            if options.show_display {
                match reader.get_rendered_display_fields(&o, &layout).await {
                    Ok(rendered_fields) => Ok(IotaObjectResponse::new_with_data(
                        IotaObjectData::new(object_ref, o, layout, &options, rendered_fields)?,
                    )),
                    Err(e) => Ok(IotaObjectResponse::new(
                        Some(IotaObjectData::new(object_ref, o, layout, &options, None)?),
                        Some(IotaObjectResponseError::Display {
                            error: e.to_string(),
                        }),
                    )),
                }
            } else {
                Ok(IotaObjectResponse::new_with_data(IotaObjectData::new(
                    object_ref, o, layout, &options, None,
                )?))
            }
        }
        ObjectRead::Deleted(object_ref) => Ok(IotaObjectResponse::new_with_error(
            IotaObjectResponseError::Deleted {
                object_id: object_ref.object_id,
                version: object_ref.version.into(),
                digest: object_ref.digest,
            },
        )),
    }
}

#[async_trait]
impl IndexerApiServer for IndexerApi {
    async fn get_owned_objects(
        &self,
        address: Address,
        query: Option<IotaObjectResponseQuery>,
        cursor: Option<OwnedObjectCursor>,
        limit: Option<usize>,
    ) -> RpcResult<ObjectsPage> {
        let limit = cap_page_limit(limit);
        if limit == 0 {
            return Ok(ObjectsPage::empty());
        }
        self.get_owned_objects_internal(address, query, cursor, limit)
            .await
    }

    async fn query_transaction_blocks(
        &self,
        query: IotaTransactionBlockResponseQuery,
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        descending_order: Option<bool>,
    ) -> RpcResult<TransactionBlocksPage> {
        let limit = cap_page_limit(limit);
        if limit == 0 {
            return Ok(TransactionBlocksPage::empty());
        }
        let (mut results, oldest_available_checkpoint) = self
            .inner
            .query_transaction_blocks_in_blocking_task(
                query.filter,
                query.options.unwrap_or_default(),
                cursor,
                limit + 1,
                descending_order.unwrap_or(false),
            )
            .await?;

        let has_next_page = results.len() > limit;
        results.truncate(limit);
        let next_cursor = results.last().map(|o| o.digest);
        Ok(Page {
            data: results,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: Some(oldest_available_checkpoint.into()),
        })
    }

    async fn query_transaction_blocks_v2(
        &self,
        query: IotaTransactionBlockResponseQueryV2,
        cursor: Option<TransactionDigest>,
        limit: Option<usize>,
        descending_order: Option<bool>,
    ) -> RpcResult<TransactionBlocksPage> {
        let limit = cap_page_limit(limit);
        if limit == 0 {
            return Ok(TransactionBlocksPage::empty());
        }
        let (mut results, oldest_available_checkpoint) = self
            .inner
            .query_transaction_blocks_in_blocking_task_v2(
                query.filter,
                query.options.unwrap_or_default(),
                cursor,
                limit + 1,
                descending_order.unwrap_or(false),
            )
            .await?;

        let has_next_page = results.len() > limit;
        results.truncate(limit);
        let next_cursor = results.last().map(|o| o.digest);
        Ok(Page {
            data: results,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: Some(oldest_available_checkpoint.into()),
        })
    }

    async fn query_events(
        &self,
        query: EventFilter,
        // exclusive cursor if `Some`, otherwise start from the beginning
        cursor: Option<EventID>,
        limit: Option<usize>,
        descending_order: Option<bool>,
    ) -> RpcResult<EventPage> {
        common::validate_cursor(cursor.map(|c| c.event_seq))?;
        let limit = cap_page_limit(limit);
        if limit == 0 {
            return Ok(EventPage::empty());
        }
        let descending_order = descending_order.unwrap_or(false);
        let (mut results, oldest_available_checkpoint) = self
            .inner
            .query_only_checkpointed_events_in_blocking_task(
                query,
                cursor,
                limit + 1,
                descending_order,
            )
            .await?;

        let has_next_page = results.len() > limit;
        results.truncate(limit);
        let next_cursor = results.last().map(|o| o.id);
        Ok(Page {
            data: results,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: Some(oldest_available_checkpoint.into()),
        })
    }

    async fn get_dynamic_fields(
        &self,
        parent_object_id: ObjectId,
        cursor: Option<ObjectId>,
        limit: Option<usize>,
    ) -> RpcResult<DynamicFieldPage> {
        let limit = cap_page_limit(limit);
        if limit == 0 {
            return Ok(DynamicFieldPage::empty());
        }
        let mut results = self
            .inner
            .get_dynamic_fields_in_blocking_task(parent_object_id, cursor, limit + 1)
            .await?;

        let has_next_page = results.len() > limit;
        results.truncate(limit);
        let next_cursor = results.last().map(|o| o.object_id);
        Ok(Page {
            data: results.into_iter().map(Into::into).collect(),
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: None,
        })
    }

    async fn get_smart_accounts(
        &self,
        key_id: Digest,
        cursor: Option<ObjectId>,
        limit: Option<usize>,
    ) -> RpcResult<SmartAccountsPage> {
        let limit = cap_page_limit(limit);
        let mut results = self
            .inner
            .get_smart_accounts_in_blocking_task(key_id, cursor, limit + 1)
            .await?;

        let has_next_page = results.len() > limit;
        results.truncate(limit);
        let next_cursor = results.last().copied();
        Ok(Page {
            data: results,
            next_cursor,
            has_next_page,
            oldest_available_checkpoint: None,
        })
    }

    async fn get_dynamic_field_object(
        &self,
        parent_object_id: ObjectId,
        name: DynamicFieldName,
    ) -> RpcResult<IotaObjectResponse> {
        self.get_dynamic_field_object(
            parent_object_id,
            name,
            Some(IotaObjectDataOptions::full_content()),
        )
        .await
    }

    async fn get_dynamic_field_object_v2(
        &self,
        parent_object_id: ObjectId,
        name: DynamicFieldName,
        options: Option<IotaObjectDataOptions>,
    ) -> RpcResult<IotaObjectResponse> {
        self.get_dynamic_field_object(parent_object_id, name, options)
            .await
    }

    async fn iota_names_lookup(&self, name: &str) -> RpcResult<Option<IotaNameRecord>> {
        let name: Name = name.parse().map_err(IndexerError::IotaNames)?;

        // Construct the record id to lookup.
        let record_id = self.iota_names_config.record_field_id(&name);

        // Gather the requests to fetch in the multi_get_objs.
        let mut requests = vec![record_id];

        // We only want to fetch both the child and the parent if the name is a
        // subname.
        let parent_record_id = name.parent().map(|parent_name| {
            let parent_record_id = self.iota_names_config.record_field_id(&parent_name);
            requests.push(parent_record_id);
            parent_record_id
        });

        // Fetch both parent (if subname) and child records in a single get query.
        // We do this as we do not know if the subname is a node or leaf record.
        let mut name_object_map = self
            .inner
            .multi_get_objects_in_blocking_task(requests)
            .await?
            .into_iter()
            .map(iota_types::object::Object::try_from)
            .try_fold(HashMap::new(), |mut map, res| {
                let obj = res?;
                map.insert(obj.id(), obj.into_inner().try_into()?);
                Ok::<HashMap<ObjectId, NameRecord>, IndexerError>(map)
            })?;

        // Extract the name record for the provided name
        let Some(name_record) = name_object_map.remove(&record_id) else {
            return Ok(None);
        };

        // get latest timestamp to check expiration.
        let current_timestamp = self
            .inner
            .get_latest_checkpoint_timestamp_ms_in_blocking_task()
            .await?;

        // If the provided name is a `node` record, we can check for expiration
        if !name_record.is_leaf_record() {
            return if !name_record.is_node_expired(current_timestamp) {
                Ok(Some(name_record.into()))
            } else {
                Err(IndexerError::IotaNames(IotaNamesError::NameExpired).into())
            };
        } else {
            // Handle the `leaf` record case which requires to check the parent for
            // expiration.
            let parent_record_id = parent_record_id.expect("leaf record should have a parent");
            // If the parent record is not found for the existing leaf, we consider it
            // expired.
            let parent_record = name_object_map
                .remove(&parent_record_id)
                .ok_or_else(|| IndexerError::IotaNames(IotaNamesError::NameExpired))?;

            if parent_record.is_valid_leaf_parent(&name_record)
                && !parent_record.is_node_expired(current_timestamp)
            {
                return Ok(Some(name_record.into()));
            } else {
                return Err(IndexerError::IotaNames(IotaNamesError::NameExpired).into());
            }
        }
    }

    async fn iota_names_reverse_lookup(&self, address: Address) -> RpcResult<Option<String>> {
        let reverse_record_id = self.iota_names_config.reverse_record_field_id(&address);

        let Some(field_reverse_record_object) = self
            .inner
            .get_object_in_blocking_task(reverse_record_id)
            .await?
        else {
            return Ok(None);
        };

        let name = field_reverse_record_object
            .to_rust::<Field<Address, Name>>()
            .map_err(|e| {
                IndexerError::PersistentStorageDataCorruption(format!(
                    "Malformed Object {reverse_record_id}: {e}"
                ))
            })?
            .value;

        let name = name.to_string();

        // Tries to resolve the name, to verify it is not expired.
        let resolved_record = self.iota_names_lookup(&name).await?;

        // If we do not have a resolved address, we do not include the name in the
        // result.
        if resolved_record.is_none() {
            return Ok(None);
        }

        Ok(Some(name))
    }

    async fn iota_names_find_all_registration_nfts(
        &self,
        address: Address,
        cursor: Option<OwnedObjectCursor>,
        limit: Option<usize>,
        options: Option<IotaObjectDataOptions>,
    ) -> RpcResult<ObjectsPage> {
        let query = IotaObjectResponseQuery {
            filter: Some(IotaObjectDataFilter::StructType(NameRegistration::type_(
                self.iota_names_config.package_address,
            ))),
            options,
        };

        let owned_objects = self
            .get_owned_objects(address, Some(query), cursor, limit)
            .await?;

        Ok(owned_objects)
    }
}

impl IotaRpcModule for IndexerApi {
    fn rpc(self) -> RpcModule<Self> {
        self.into_rpc()
    }

    fn rpc_doc_module() -> Module {
        iota_json_rpc_api::IndexerApiOpenRpc::module_doc()
    }
}
