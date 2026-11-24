// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use iota_grpc_types::{
    field::FieldMaskTree,
    v1::{
        bcs::BcsData,
        checkpoint::{Checkpoint, CheckpointContents, CheckpointSummary},
        epoch::{EpochCloseProof, ProtocolAttributes, ProtocolConfig, ProtocolFeatureFlags},
        event::{Event, Events},
        object::{Display, DisplayField, Object, Objects},
        signatures::{UserSignature, UserSignatures},
        transaction::{ExecutedTransaction, Transaction, TransactionEffects, TransactionEvents},
        types::{Address, ObjectReference},
        versioned::{VersionedCheckpointSummary, VersionedEvent, VersionedObject},
    },
};
use iota_protocol_config::ProtocolConfig as IotaProtocolConfig;
use iota_types::iota_sdk_types_conversions::SdkTypeConversionError;

use crate::{
    GrpcReader,
    error::RpcError,
    utils::{mask_names_field, render_json_with_layout},
    validation::object_id_proto,
};

pub trait Merge<T> {
    type Error;

    fn merge(&mut self, source: T, mask: &FieldMaskTree) -> Result<(), Self::Error>;

    fn merge_from(source: T, mask: &FieldMaskTree) -> Result<Self, Self::Error>
    where
        Self: std::default::Default,
    {
        let mut message = Self::default();
        message.merge(source, mask)?;
        Ok(message)
    }
}

impl Merge<&IotaProtocolConfig> for ProtocolConfig {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &IotaProtocolConfig,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::PROTOCOL_VERSION_FIELD.name) {
            self.protocol_version = Some(source.version.as_u64());
        }

        // `map_field_filter` handles the wildcard-vs-explicit distinction:
        // - None: field not explicitly requested (skip)
        // - Some(None): field requested without specific keys (include all entries)
        // - Some(Some(keys)): only these keys were requested
        if let Some(filter) = mask.map_field_filter(Self::FEATURE_FLAGS_FIELD.name) {
            let flags = match filter {
                None => source.feature_map().into_iter().collect(),
                Some(keys) => source
                    .feature_map()
                    .into_iter()
                    .filter(|(k, _)| keys.contains(k))
                    .collect(),
            };
            self.feature_flags = Some(ProtocolFeatureFlags::default().with_flags(flags));
        }

        // `map_field_filter` handles the wildcard-vs-explicit distinction:
        // - None: field not explicitly requested (skip)
        // - Some(None): field requested without specific keys (include all entries)
        // - Some(Some(keys)): only these keys were requested
        if let Some(filter) = mask.map_field_filter(Self::ATTRIBUTES_FIELD.name) {
            let attrs = match filter {
                None => source
                    .attr_map()
                    .into_iter()
                    .filter_map(|(k, v)| v.map(|v| (k, v.to_string())))
                    .collect(),
                Some(keys) => source
                    .attr_map()
                    .into_iter()
                    .filter(|(k, _)| keys.contains(k))
                    .filter_map(|(k, v)| v.map(|v| (k, v.to_string())))
                    .collect(),
            };
            self.attributes = Some(ProtocolAttributes::default().with_attributes(attrs));
        }

        Ok(())
    }
}

// Signature implementations
impl Merge<&iota_sdk_types::UserSignature> for UserSignature {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::UserSignature,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::serialize(source)?);
        }

        Ok(())
    }
}

impl Merge<&UserSignature> for UserSignature {
    type Error = RpcError;

    fn merge(&mut self, source: &UserSignature, mask: &FieldMaskTree) -> Result<(), Self::Error> {
        let UserSignature { bcs, .. } = source;

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = bcs.clone();
        }

        Ok(())
    }
}

impl Merge<&iota_types::transaction::TransactionEnvelope> for UserSignatures {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_types::transaction::TransactionEnvelope,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Get signatures directly from transaction without converting the whole
        // transaction
        let tx_signatures = source.signatures();

        self.signatures = tx_signatures
            .iter()
            .map(|sig| UserSignature::merge_from(sig, mask))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

impl Merge<&iota_sdk_types::SignedTransaction> for UserSignatures {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::SignedTransaction,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Use mask directly — UserSignatures is a transparent wrapper
        self.signatures = source
            .signatures
            .iter()
            .map(|sig| UserSignature::merge_from(sig, mask))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

impl Merge<&UserSignatures> for UserSignatures {
    type Error = RpcError;

    fn merge(&mut self, source: &UserSignatures, mask: &FieldMaskTree) -> Result<(), Self::Error> {
        // Use mask directly — UserSignatures is a transparent wrapper
        self.signatures = source
            .signatures
            .iter()
            .map(|sig| UserSignature::merge_from(sig, mask))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

// Event implementations
impl Merge<&iota_sdk_types::TransactionEvents> for Events {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::TransactionEvents,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Use mask directly — Events is a transparent wrapper
        // TransactionEvents is a tuple struct with Vec<Event> at index 0
        self.events = source
            .0
            .iter()
            .map(|event| {
                Event::merge_from(event, mask).map_err(|e| e.with_context("failed to merge event"))
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

impl Merge<&iota_sdk_types::Event> for Event {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::Event,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::serialize(&VersionedEvent::V1(source.clone()))?);
        }

        if mask.contains(Self::PACKAGE_ID_FIELD.name) {
            self.package_id = Some(object_id_proto(&source.package_id));
        }

        if mask.contains(Self::MODULE_FIELD.name) {
            self.module = Some(source.module.to_string());
        }

        if mask.contains(Self::SENDER_FIELD.name) {
            self.sender = Some(Address::default().with_address(source.sender.as_bytes().to_vec()));
        }

        if mask.contains(Self::EVENT_TYPE_FIELD.name) {
            self.event_type = Some(source.struct_tag.to_string());
        }

        if mask.contains(Self::BCS_CONTENTS_FIELD.name) {
            self.bcs_contents = Some(BcsData::default().with_data(source.contents.clone()));
        }

        Ok(())

        // json_contents is not populated here by default - it requires Move
        // type layout information which is not available at this level.
        // The caller should use `populate_json_contents_with_layout` if
        // json_contents is needed.
    }
}

// Object implementations
impl Merge<iota_types::object::Object> for Object {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: iota_types::object::Object,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if !mask.contains(Self::REFERENCE_FIELD.name) && !mask.contains(Self::BCS_FIELD.name) {
            // No need to convert if no field is requested
            return Ok(());
        }

        let sdk_object: iota_sdk_types::Object =
            source.try_into().map_err(|e: SdkTypeConversionError| {
                RpcError::from(e).with_context("failed to convert object")
            })?;

        Merge::merge(self, &sdk_object, mask)
    }
}

impl Merge<&iota_sdk_types::Object> for Object {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::Object,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::serialize(&VersionedObject::V1(source.clone()))?);
        }

        if mask.contains(Self::REFERENCE_FIELD.name) {
            let reference = if let Some(reference_mask) = mask.subtree(Self::REFERENCE_FIELD.name) {
                // Check for nested fields within reference
                let mut ref_builder = ObjectReference::default();

                if reference_mask.contains(ObjectReference::OBJECT_ID_FIELD.name) {
                    ref_builder = ref_builder.with_object_id(source.id());
                }

                if reference_mask.contains(ObjectReference::VERSION_FIELD.name) {
                    ref_builder = ref_builder.with_version(source.version().as_u64());
                }

                if reference_mask.contains(ObjectReference::DIGEST_FIELD.name) {
                    ref_builder = ref_builder.with_digest(source.digest());
                }

                ref_builder
            } else {
                // If no subtree, include all reference fields
                ObjectReference::default()
                    .with_object_id(source.id())
                    .with_version(source.version().as_u64())
                    .with_digest(source.digest())
            };

            self.reference = Some(reference);
        }

        Ok(())
    }
}

impl Merge<&Object> for Object {
    type Error = RpcError;

    fn merge(&mut self, source: &Object, mask: &FieldMaskTree) -> Result<(), Self::Error> {
        if mask.contains(Self::REFERENCE_FIELD.name) {
            self.reference = source.reference.clone();
        }

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = source.bcs.clone();
        }

        Ok(())
    }
}

/// Builds an [`Object`] proto and, when the read mask names them explicitly,
/// renders `json` from the object's Move contents and `display` from its type's
/// on-chain Display template.
///
/// Both need Move type-layout resolution via the reader (and `display` a
/// display-index lookup), so they are gated with [`mask_names_field`]: a bare
/// parent or `*` wildcard does not pull them in. Packages have no Move contents
/// and never get a `json` or `display`.
pub(crate) fn merge_object(
    source: iota_types::object::Object,
    reader: &Arc<GrpcReader>,
    max_json_move_value_size: usize,
    mask: &FieldMaskTree,
) -> Result<Object, RpcError> {
    merge_object_with_layout(source, reader, max_json_move_value_size, mask, None)
}

/// Like [`merge_object`], but renders `json`/`display` from an already-resolved
/// Move type layout instead of resolving it again through the reader.
///
/// `layout`, when `Some`, must be the layout of `source`'s own type. Pass `None`
/// to resolve it on demand, which is what [`merge_object`] does. A caller that
/// has already resolved the layout for another reason (e.g. to decode the
/// object's fields) passes it here so the same type is not resolved twice.
pub(crate) fn merge_object_with_layout(
    source: iota_types::object::Object,
    reader: &Arc<GrpcReader>,
    max_json_move_value_size: usize,
    mask: &FieldMaskTree,
    layout: Option<&move_core_types::annotated_value::MoveTypeLayout>,
) -> Result<Object, RpcError> {
    let wants_json = mask_names_field(mask, Object::JSON_FIELD.name);
    let wants_display = mask_names_field(mask, Object::DISPLAY_FIELD.name);

    // None of the object fields can be produced without the SDK conversion, so
    // skip it (and its possible failure) when the mask asks for nothing we would
    // populate. Mirrors the short-circuit in `Merge<iota_types::object::Object>`
    // and keeps empty-mask reads cheap on the streaming path.
    if !mask.contains(Object::REFERENCE_FIELD.name)
        && !mask.contains(Object::BCS_FIELD.name)
        && !wants_json
        && !wants_display
    {
        return Ok(Object::default());
    }

    let sdk_object: iota_sdk_types::Object =
        source.try_into().map_err(|e: SdkTypeConversionError| {
            RpcError::from(e).with_context("failed to convert object")
        })?;

    let mut object = Object::default();
    object.merge(&sdk_object, mask)?;

    // `json` and `display` both render from the object's Move type layout. When
    // the caller did not supply it, resolve it once here and share the whole
    // outcome: `json` renders from the layout when it resolves and is otherwise
    // best-effort, while `display` reports the specific failure (below) rather
    // than resolving the same type a second time.
    let own_layout = match (
        layout.is_none() && (wants_json || wants_display),
        sdk_object.data(),
    ) {
        (true, iota_sdk_types::ObjectData::Struct(move_struct)) => {
            Some(reader.get_type_layout(&move_struct.type_tag()))
        }
        _ => None,
    };
    let json_layout = layout.or_else(|| {
        own_layout
            .as_ref()
            .and_then(|resolved| resolved.as_ref().ok())
            .and_then(|layout| layout.as_ref())
    });

    if wants_json {
        if let iota_sdk_types::ObjectData::Struct(move_struct) = sdk_object.data() {
            object.json = json_layout.and_then(|layout| {
                render_json_with_layout(max_json_move_value_size, layout, move_struct.contents())
            });
        }
    }

    if wants_display {
        object.display = render_object_display(&sdk_object, reader, layout, own_layout.as_ref())?;
    }

    Ok(object)
}

/// Renders an object's on-chain Display template, or `None` when its type has
/// no Display (or it is not a Move object).
///
/// A failure that applies to the whole template — the type's layout cannot be
/// resolved — yields a [`Display`] carrying only its top-level `error`. A
/// single field that fails to render yields a [`DisplayField`] carrying that
/// field's `error`, leaving the rest intact.
fn render_object_display(
    sdk_object: &iota_sdk_types::Object,
    reader: &Arc<GrpcReader>,
    caller_layout: Option<&move_core_types::annotated_value::MoveTypeLayout>,
    resolved_layout: Option<
        &anyhow::Result<Option<move_core_types::annotated_value::MoveTypeLayout>>,
    >,
) -> Result<Option<Display>, RpcError> {
    use iota_types::object::MoveStructExt;

    let iota_sdk_types::ObjectData::Struct(move_struct) = sdk_object.data() else {
        return Ok(None);
    };
    let type_tag = move_struct.type_tag();
    let iota_sdk_types::TypeTag::Struct(struct_tag) = &type_tag else {
        return Ok(None);
    };

    let template_fields = match reader.get_display_fields(struct_tag) {
        Ok(Some(template_fields)) => template_fields,
        Ok(None) => return Ok(None),
        // Best-effort, like `json`: a display-index read error surfaces as a
        // Display carrying the error rather than failing the object — so one
        // object's failure does not abort a whole `list_owned_objects` page.
        Err(e) => {
            return Ok(Some(Display::default().with_error(display_error_status(e))));
        }
    };

    // Interpolate the templates against the object's annotated Move value,
    // reusing the layout the caller resolved once (shared with `json` when both
    // were requested) instead of resolving the same type again here.
    use move_core_types::annotated_value::MoveTypeLayout;
    let layout = match caller_layout {
        Some(MoveTypeLayout::Struct(layout)) => layout,
        Some(_) => {
            return Ok(Some(
                Display::default().with_error(display_error_status("unresolved type layout")),
            ));
        }
        None => match resolved_layout {
            Some(Ok(Some(MoveTypeLayout::Struct(layout)))) => layout,
            Some(Ok(_)) | None => {
                return Ok(Some(
                    Display::default().with_error(display_error_status("unresolved type layout")),
                ));
            }
            Some(Err(e)) => {
                return Ok(Some(Display::default().with_error(display_error_status(e))));
            }
        },
    };
    // Display renders against the raw annotated Move struct, the representation
    // GraphQL uses (`DisplayFieldLookup for MoveStruct`). JSON-RPC renders against
    // the flattened `IotaMoveStruct` instead, so a template that indexes into a
    // framework wrapper (e.g. `{id.id}`) resolves here but not there; ordinary
    // templates (`{name}`, `{image_url}`) render identically on both.
    let move_value = match move_struct.to_move_struct(layout) {
        Ok(move_value) => move_value,
        Err(e) => {
            return Ok(Some(Display::default().with_error(display_error_status(e))));
        }
    };

    let mut output_budget = iota_json_rpc_types::MAX_DISPLAY_OUTPUT_SIZE;
    let fields = template_fields
        .iter()
        .map(|(name, template)| {
            let field = DisplayField::default().with_name(name.clone());
            match iota_json_rpc_types::render_display_template(
                template,
                &move_value,
                &mut output_budget,
            ) {
                Ok(value) => field.with_value(value),
                Err(e) => field.with_error(display_error_status(e)),
            }
        })
        .collect();

    Ok(Some(Display::default().with_fields(fields)))
}

/// A `google.rpc.Status` for a Display rendering failure.
fn display_error_status(error: impl std::fmt::Display) -> iota_grpc_types::google::rpc::Status {
    RpcError::internal().with_context(error).into_status_proto()
}

/// Builds a proto [`Objects`] from owned objects, rendering each through
/// [`merge_object`] so their object fields are populated the same way as a
/// direct object read, including any server-rendered field a reader-less
/// conversion cannot produce.
///
/// The transaction and checkpoint paths hold their objects as
/// `iota_types::object::Object` and carry the reader needed to resolve them,
/// so they render here instead of through a reader-less conversion that could
/// only fill `reference`/`bcs`.
pub(crate) fn merge_objects(
    source: Option<Vec<iota_types::object::Object>>,
    reader: &Arc<GrpcReader>,
    max_json_move_value_size: usize,
    mask: &FieldMaskTree,
) -> Result<Objects, RpcError> {
    let mut objects = Objects::default();
    if let Some(source) = source {
        objects.objects = source
            .into_iter()
            .map(|obj| merge_object(obj, reader, max_json_move_value_size, mask))
            .collect::<Result<Vec<_>, _>>()?;
    }
    Ok(objects)
}

impl Merge<&Objects> for Objects {
    type Error = RpcError;

    fn merge(&mut self, source: &Objects, mask: &FieldMaskTree) -> Result<(), Self::Error> {
        // Use mask directly — Objects is a transparent wrapper
        self.objects = source
            .objects
            .iter()
            .map(|obj| Object::merge_from(obj, mask))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(())
    }
}

// Checkpoint implementations
impl Merge<&iota_sdk_types::CheckpointSummary> for CheckpointSummary {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::CheckpointSummary,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::serialize(&VersionedCheckpointSummary::V1(
                source.clone(),
            ))?);
        }

        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = Some(source.digest().into());
        }

        Ok(())
    }
}

impl Merge<&CheckpointSummary> for CheckpointSummary {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &CheckpointSummary,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        let CheckpointSummary { bcs, digest, .. } = source;

        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = digest.clone();
        }

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = bcs.clone();
        }

        Ok(())
    }
}

impl Merge<&iota_sdk_types::CheckpointContents> for CheckpointContents {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::CheckpointContents,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::BCS_FIELD.name) {
            // CheckpointContents has a custom Serialize impl that embeds
            // a BCS enum discriminant byte, so no versioned wrapper needed.
            self.bcs = Some(BcsData::serialize(source)?);
        }

        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = Some(source.digest().into());
        }

        Ok(())
    }
}

impl Merge<&CheckpointContents> for CheckpointContents {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &CheckpointContents,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        let CheckpointContents { bcs, digest, .. } = source;

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = bcs.clone();
        }

        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = digest.clone();
        }

        Ok(())
    }
}

impl Merge<&iota_sdk_types::CheckpointSummary> for Checkpoint {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::CheckpointSummary,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if let Some(submask) = mask.subtree(Self::SUMMARY_FIELD.name) {
            self.summary = Some(CheckpointSummary::merge_from(source, &submask)?);
        }

        Ok(())
    }
}

impl Merge<&iota_types::crypto::AuthorityStrongQuorumSignInfo> for Checkpoint {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_types::crypto::AuthorityStrongQuorumSignInfo,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::SIGNATURE_FIELD.name) {
            let signature = iota_sdk_types::ValidatorAggregatedSignature::from(source.clone());
            self.signature = Some(signature.into());
        }

        Ok(())
    }
}

impl Merge<&iota_sdk_types::CheckpointContents> for Checkpoint {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::CheckpointContents,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if let Some(submask) = mask.subtree(Self::CONTENTS_FIELD.name) {
            self.contents = Some(CheckpointContents::merge_from(source, &submask)?);
        }

        Ok(())
    }
}

impl Merge<&Checkpoint> for Checkpoint {
    type Error = RpcError;

    fn merge(&mut self, source: &Checkpoint, mask: &FieldMaskTree) -> Result<(), Self::Error> {
        let Checkpoint {
            sequence_number,
            summary,
            signature,
            contents,
            ..
        } = source;

        if mask.contains(Self::SEQUENCE_NUMBER_FIELD.name) {
            self.sequence_number = *sequence_number;
        }

        if let Some(submask) = mask.subtree(Self::SUMMARY_FIELD.name) {
            self.summary = summary
                .as_ref()
                .map(|summary| CheckpointSummary::merge_from(summary, &submask))
                .transpose()?;
        }

        if mask.contains(Self::SIGNATURE_FIELD.name) {
            self.signature = signature.clone();
        }

        if let Some(submask) = mask.subtree(Self::CONTENTS_FIELD.name) {
            self.contents = contents
                .as_ref()
                .map(|contents| CheckpointContents::merge_from(contents, &submask))
                .transpose()?;
        }

        Ok(())
    }
}

// Transaction implementations
impl Merge<&iota_sdk_types::TransactionEffects> for TransactionEffects {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::TransactionEffects,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Set digest if requested
        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = Some(source.digest().into());
        }

        // Set BCS if requested
        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::serialize(source)?);
        }

        Ok(())
    }
}

impl Merge<&TransactionEffects> for TransactionEffects {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionEffects,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = source.digest.clone();
        }

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = source.bcs.clone();
        }

        Ok(())
    }
}

impl Merge<&iota_sdk_types::TransactionEvents> for TransactionEvents {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::TransactionEvents,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        // Set digest if requested
        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = Some(source.digest().into());
        }

        if let Some(events_mask) = mask.subtree(Self::EVENTS_FIELD.name) {
            self.events = Some(Events::merge_from(source, &events_mask)?);
        }

        Ok(())
    }
}

impl Merge<&TransactionEvents> for TransactionEvents {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &TransactionEvents,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = source.digest.clone();
        }

        if mask.contains(Self::EVENTS_FIELD.name) {
            self.events = source.events.clone();
        }

        Ok(())
    }
}

impl Merge<&ExecutedTransaction> for ExecutedTransaction {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &ExecutedTransaction,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        let ExecutedTransaction {
            transaction,
            signatures,
            effects,
            events,
            checkpoint,
            timestamp,
            input_objects,
            output_objects,
            ..
        } = source;

        if let Some(submask) = mask.subtree(Self::TRANSACTION_FIELD.name) {
            if let Some(tx) = transaction {
                self.transaction = Some(Transaction::merge_from(tx, &submask)?);
            }
        }

        if let Some(submask) = mask.subtree(Self::SIGNATURES_FIELD.name) {
            if let Some(sigs) = signatures {
                self.signatures = Some(UserSignatures::merge_from(sigs, &submask)?);
            }
        }

        if let Some(submask) = mask.subtree(Self::EFFECTS_FIELD.name) {
            if let Some(fx) = effects {
                self.effects = Some(TransactionEffects::merge_from(fx, &submask)?);
            }
        }

        if let Some(submask) = mask.subtree(Self::EVENTS_FIELD.name) {
            if let Some(ev) = events {
                self.events = Some(TransactionEvents::merge_from(ev, &submask)?);
            }
        }

        if mask.contains(Self::CHECKPOINT_FIELD.name) {
            self.checkpoint = *checkpoint;
        }

        if mask.contains(Self::TIMESTAMP_FIELD.name) {
            self.timestamp = *timestamp;
        }

        if let Some(submask) = mask.subtree(Self::INPUT_OBJECTS_FIELD.name) {
            if let Some(objs) = input_objects {
                self.input_objects = Some(Objects::merge_from(objs, &submask)?);
            }
        }

        if let Some(submask) = mask.subtree(Self::OUTPUT_OBJECTS_FIELD.name) {
            if let Some(objs) = output_objects {
                self.output_objects = Some(Objects::merge_from(objs, &submask)?);
            }
        }

        Ok(())
    }
}

impl Merge<&iota_types::transaction::TransactionEnvelope> for Transaction {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_types::transaction::TransactionEnvelope,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if !mask.contains(Self::DIGEST_FIELD.name) && !mask.contains(Self::BCS_FIELD.name) {
            // No need to convert if no field is requested
            return Ok(());
        }

        Merge::merge(self, source.transaction(), mask)
    }
}

impl Merge<&iota_sdk_types::Transaction> for Transaction {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_sdk_types::Transaction,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = Some((source.digest()).into());
        }

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = Some(BcsData::serialize(&source)?);
        }

        Ok(())
    }
}

impl Merge<&Transaction> for Transaction {
    type Error = RpcError;

    fn merge(&mut self, source: &Transaction, mask: &FieldMaskTree) -> Result<(), Self::Error> {
        let Transaction { bcs, digest, .. } = source;

        if mask.contains(Self::DIGEST_FIELD.name) {
            self.digest = digest.clone();
        }

        if mask.contains(Self::BCS_FIELD.name) {
            self.bcs = bcs.clone();
        }

        Ok(())
    }
}

// EpochCloseProof implementation
impl Merge<&iota_types::storage::EpochInfoV1Entry> for EpochCloseProof {
    type Error = RpcError;

    fn merge(
        &mut self,
        source: &iota_types::storage::EpochInfoV1Entry,
        mask: &FieldMaskTree,
    ) -> Result<(), Self::Error> {
        if let Some(submask) = mask.subtree(Self::CHECKPOINT_FIELD.name) {
            let summary = &source.last_checkpoint_summary;

            let mut checkpoint_proto =
                Checkpoint::default().with_sequence_number(summary.data().sequence_number());

            Merge::merge(&mut checkpoint_proto, summary.data(), &submask)
                .map_err(|e| e.with_context("failed to merge checkpoint summary"))?;
            Merge::merge(
                &mut checkpoint_proto,
                &source.last_checkpoint_contents,
                &submask,
            )
            .map_err(|e| e.with_context("failed to merge checkpoint contents"))?;
            Merge::merge(&mut checkpoint_proto, summary.auth_sig(), &submask)
                .map_err(|e| e.with_context("failed to merge checkpoint signature"))?;

            self.checkpoint = Some(checkpoint_proto);
        }

        if let Some(submask) = mask.subtree(Self::END_OF_EPOCH_TRANSACTION_EFFECTS_FIELD.name) {
            self.end_of_epoch_transaction_effects = Some(TransactionEffects::merge_from(
                &source.end_of_epoch_tx_effects,
                &submask,
            )?);
        }

        if let Some(submask) = mask.subtree(Self::END_OF_EPOCH_TRANSACTION_EVENTS_FIELD.name) {
            self.end_of_epoch_transaction_events = Some(TransactionEvents::merge_from(
                &source.end_of_epoch_tx_events,
                &submask,
            )?);
        }

        if mask.contains(Self::BCS_NEXT_EPOCH_SYSTEM_STATE_OBJECTS_FIELD.name) {
            // Raw bytes as originally stored, not re-serialized — unlike the
            // generic `Object` conversion, this preserves the exact bytes a
            // caller's `ObjectDigest`s commit to.
            self.bcs_next_epoch_system_state_objects = source
                .next_epoch_start_system_state_objects
                .iter()
                .map(|raw_bytes| BcsData::from(raw_bytes.clone()))
                .collect();
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use iota_grpc_types::{field::FieldMaskUtil, v1::epoch::ProtocolConfig};
    use iota_protocol_config::{Chain, ProtocolConfig as IotaProtocolConfig};
    use prost_types::FieldMask;

    use super::*;

    fn make_iota_protocol_config() -> IotaProtocolConfig {
        IotaProtocolConfig::get_for_version(1.into(), Chain::Testnet)
    }

    // ── attributes ──────────────────────────────────────────────────────────

    #[test]
    fn test_protocol_config_merge_attributes_returns_all() {
        // "attributes" → all non-None entries from attr_map()
        let source = make_iota_protocol_config();
        let expected_count = source
            .attr_map()
            .into_values()
            .filter(Option::is_some)
            .count();
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths(["attributes"]));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        assert_eq!(result.attributes.unwrap().attributes.len(), expected_count);
    }

    #[test]
    fn test_protocol_config_merge_explicit_attribute_key() {
        // "attributes.<key>" → only that one attribute
        let source = make_iota_protocol_config();
        let key = source
            .attr_map()
            .into_iter()
            .find(|(_, v)| v.is_some())
            .map(|(k, _)| k)
            .unwrap();
        let path = format!("attributes.{key}");
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths([&path]));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        let attrs = result.attributes.unwrap().attributes;
        assert_eq!(attrs.len(), 1);
        assert!(attrs.contains_key(&key));
    }

    #[test]
    fn test_protocol_config_merge_multiple_attribute_keys() {
        // Multiple "attributes.<key>" → only those keys
        let source = make_iota_protocol_config();
        let keys: Vec<String> = source
            .attr_map()
            .into_iter()
            .filter(|(_, v)| v.is_some())
            .map(|(k, _)| k)
            .take(2)
            .collect();
        assert_eq!(keys.len(), 2, "expected at least 2 non-None attributes");
        let paths: Vec<String> = keys.iter().map(|k| format!("attributes.{k}")).collect();
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths(
            paths.iter().map(String::as_str),
        ));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        let attrs = result.attributes.unwrap().attributes;
        assert_eq!(attrs.len(), 2);
        assert!(attrs.contains_key(&keys[0]));
        assert!(attrs.contains_key(&keys[1]));
    }

    // ── feature_flags ────────────────────────────────────────────────────────

    #[test]
    fn test_protocol_config_merge_flags_returns_all() {
        // "feature_flags" → all entries from feature_map()
        let source = make_iota_protocol_config();
        let expected_count = source.feature_map().len();
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths(["feature_flags"]));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        assert_eq!(result.feature_flags.unwrap().flags.len(), expected_count);
    }

    #[test]
    fn test_protocol_config_merge_explicit_flag_key() {
        // "feature_flags.<key>" → only that one flag
        let source = make_iota_protocol_config();
        let key = source.feature_map().into_keys().next().unwrap();
        let path = format!("feature_flags.{key}");
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths([&path]));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        let flags = result.feature_flags.unwrap().flags;
        assert_eq!(flags.len(), 1);
        assert!(flags.contains_key(&key));
    }

    #[test]
    fn test_protocol_config_merge_multiple_flag_keys() {
        // Multiple "feature_flags.<key>" → only those keys
        let source = make_iota_protocol_config();
        let keys: Vec<String> = source.feature_map().into_keys().take(2).collect();
        assert_eq!(keys.len(), 2, "expected at least 2 feature flags");
        let paths: Vec<String> = keys.iter().map(|k| format!("feature_flags.{k}")).collect();
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths(
            paths.iter().map(String::as_str),
        ));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        let flags = result.feature_flags.unwrap().flags;
        assert_eq!(flags.len(), 2);
        assert!(flags.contains_key(&keys[0]));
        assert!(flags.contains_key(&keys[1]));
    }

    #[test]
    fn test_protocol_config_merge_wildcard_does_not_populate_maps() {
        // Bare "protocol_config" wildcard must NOT populate map fields —
        // they are only populated when explicitly named in the mask.
        let source = make_iota_protocol_config();
        let mask = FieldMaskTree::new_wildcard();
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        assert!(result.feature_flags.is_none());
        assert!(result.attributes.is_none());
    }

    // ── misc ─────────────────────────────────────────────────────────────────

    #[test]
    fn test_protocol_config_merge_version_only() {
        // "protocol_version" → version set, no map fields populated
        let source = make_iota_protocol_config();
        let expected_version = source.version.as_u64();
        let mask = FieldMaskTree::from_field_mask(&FieldMask::from_paths(["protocol_version"]));
        let result = ProtocolConfig::merge_from(&source, &mask).unwrap();
        assert_eq!(result.protocol_version, Some(expected_version));
        assert!(result.feature_flags.is_none());
        assert!(result.attributes.is_none());
    }
}
