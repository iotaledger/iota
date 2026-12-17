// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{fmt, fmt::Display, str::FromStr};

use fastcrypto::encoding::{Base58, Base64};
use iota_sdk_types::{Address, Event, Identifier, ObjectId, StructTag, TransactionDigest};
use iota_types::{
    error::IotaResult,
    event::{EventEnvelope, EventID},
    object::bounded_visitor::BoundedVisitor,
};
use json_to_table::json_to_table;
use move_core_types::annotated_value::MoveDatatypeLayout;
use schemars::JsonSchema;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::{Value, json, value::RawValue};
use serde_with::{DisplayFromStr, serde_as};
use tabled::settings::Style as TableStyle;

use crate::{
    Page,
    iota_primitives::{
        Address as AddressSchema, Base58 as Base58Schema, Base64 as Base64Schema,
        Identifier as IdentifierSchema, ObjectId as ObjectIdSchema, StructTag as StructTagSchema,
    },
    type_and_fields_from_move_event_data,
};

pub type EventPage = Page<IotaEvent, EventID>;

/// Unique ID of an IOTA Event, the ID is a combination of transaction digest
/// and event seq number.
#[serde_as]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(rename = "EventID")]
pub struct IotaEventID {
    #[serde_as(as = "Base58Schema")]
    #[schemars(with = "Base58Schema")]
    pub tx_digest: TransactionDigest,
    #[schemars(with = "String")]
    #[serde_as(as = "DisplayFromStr")]
    pub event_seq: u64,
}

impl From<EventID> for IotaEventID {
    fn from(id: EventID) -> Self {
        Self {
            tx_digest: id.tx_digest,
            event_seq: id.event_seq,
        }
    }
}

impl From<IotaEventID> for EventID {
    fn from(id: IotaEventID) -> Self {
        Self {
            tx_digest: id.tx_digest,
            event_seq: id.event_seq,
        }
    }
}

/// The fields of a Move event as JSON text.
///
/// A [`Value`] tree of a large event takes several times the memory of its text, so the text is
/// kept and written into the response as is.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct ParsedJson(Box<RawValue>);

impl<'de> Deserialize<'de> for ParsedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ParsedJsonVisitor;

        impl<'de> Visitor<'de> for ParsedJsonVisitor {
            type Value = ParsedJson;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                <Box<RawValue>>::deserialize(MapAccessDeserializer::new(map)).map(ParsedJson)
            }

            fn visit_newtype_struct<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                Value::deserialize(deserializer).map(ParsedJson::from)
            }
        }

        // serde_json hands over the text only when asked under this name.
        deserializer.deserialize_newtype_struct("$serde_json::private::RawValue", ParsedJsonVisitor)
    }
}

impl ParsedJson {
    /// Returns the JSON text.
    pub fn get(&self) -> &str {
        self.0.get()
    }
}

impl TryFrom<&ParsedJson> for Value {
    type Error = serde_json::Error;

    /// Parses the JSON text.
    ///
    /// # Errors
    ///
    /// Fails when the text is nested deeper than the recursion limit of
    /// serde_json.
    fn try_from(parsed_json: &ParsedJson) -> Result<Self, Self::Error> {
        serde_json::from_str(parsed_json.get())
    }
}

impl From<Value> for ParsedJson {
    /// Writes `value` as JSON text.
    ///
    /// # Panics
    ///
    /// Panics if `value` cannot be written as JSON text.
    fn from(value: Value) -> Self {
        Self(serde_json::value::to_raw_value(&value).expect("a JSON value serializes to text"))
    }
}

impl PartialEq for ParsedJson {
    fn eq(&self, other: &Self) -> bool {
        self.0.get() == other.0.get()
    }
}

impl Eq for ParsedJson {}

#[serde_as]
#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename = "Event", rename_all = "camelCase")]
pub struct IotaEvent {
    /// Sequential event ID, ie (transaction seq number, event seq number).
    /// 1) Serves as a unique event ID for each fullnode
    /// 2) Also serves to sequence events for the purposes of pagination and querying. A higher id
    ///    is an event seen later by that fullnode.
    /// This ID is the "cursor" for event querying.
    #[schemars(with = "IotaEventID")]
    pub id: EventID,
    /// Move package where this event was emitted.
    #[serde_as(as = "ObjectIdSchema")]
    #[schemars(with = "ObjectIdSchema")]
    pub package_id: ObjectId,
    #[serde_as(as = "IdentifierSchema")]
    #[schemars(with = "IdentifierSchema")]
    /// Move module where this event was emitted.
    pub transaction_module: Identifier,
    /// Sender's IOTA address.
    #[serde_as(as = "AddressSchema")]
    #[schemars(with = "AddressSchema")]
    pub sender: Address,
    /// Move event type.
    #[serde(rename = "type")]
    #[schemars(with = "StructTagSchema")]
    #[serde_as(as = "StructTagSchema")]
    pub struct_tag: StructTag,
    /// Parsed json value of the event
    #[schemars(with = "Value")]
    pub parsed_json: ParsedJson,
    /// Base64 encoded bcs bytes of the move event
    #[serde(flatten)]
    pub bcs: BcsEvent,
    /// UTC timestamp in milliseconds since epoch (1/1/1970)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub timestamp_ms: Option<u64>,
}

#[serde_as]
#[derive(Eq, PartialEq, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", tag = "bcsEncoding")]
#[serde(from = "MaybeTaggedBcsEvent")]
pub enum BcsEvent {
    Base64 {
        #[serde_as(as = "Base64")]
        #[schemars(with = "Base64Schema")]
        bcs: Vec<u8>,
    },
    Base58 {
        #[serde_as(as = "Base58")]
        #[schemars(with = "Base58Schema")]
        bcs: Vec<u8>,
    },
}

impl BcsEvent {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self::Base64 { bcs: bytes }
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            BcsEvent::Base64 { bcs } => bcs.as_ref(),
            BcsEvent::Base58 { bcs } => bcs.as_ref(),
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            BcsEvent::Base64 { bcs } => bcs,
            BcsEvent::Base58 { bcs } => bcs,
        }
    }
}

#[allow(unused)]
#[serde_as]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", untagged)]
enum MaybeTaggedBcsEvent {
    Tagged(TaggedBcsEvent),
    Base58 {
        #[serde_as(as = "Base58")]
        bcs: Vec<u8>,
    },
}

#[serde_as]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "bcsEncoding")]
enum TaggedBcsEvent {
    Base64 {
        #[serde_as(as = "Base64")]
        bcs: Vec<u8>,
    },
    Base58 {
        #[serde_as(as = "Base58")]
        bcs: Vec<u8>,
    },
}

impl From<MaybeTaggedBcsEvent> for BcsEvent {
    fn from(event: MaybeTaggedBcsEvent) -> BcsEvent {
        let bcs = match event {
            MaybeTaggedBcsEvent::Tagged(TaggedBcsEvent::Base58 { bcs })
            | MaybeTaggedBcsEvent::Base58 { bcs } => bcs,
            MaybeTaggedBcsEvent::Tagged(TaggedBcsEvent::Base64 { bcs }) => bcs,
        };

        // Bytes are already decoded, force into Base64 variant to avoid serializing to
        // base58
        Self::Base64 { bcs }
    }
}

impl From<EventEnvelope> for IotaEvent {
    fn from(ev: EventEnvelope) -> Self {
        Self {
            id: EventID {
                tx_digest: ev.tx_digest,
                event_seq: ev.event_num,
            },
            package_id: ev.event.package_id,
            transaction_module: ev.event.module,
            sender: ev.event.sender,
            struct_tag: ev.event.struct_tag,
            parsed_json: ev.parsed_json.into(),
            bcs: BcsEvent::Base64 {
                bcs: ev.event.contents,
            },
            timestamp_ms: Some(ev.timestamp),
        }
    }
}

impl From<IotaEvent> for Event {
    fn from(val: IotaEvent) -> Self {
        Event {
            package_id: val.package_id,
            module: val.transaction_module,
            sender: val.sender,
            struct_tag: val.struct_tag,
            contents: val.bcs.into_bytes(),
        }
    }
}

impl IotaEvent {
    pub fn try_from(
        event: Event,
        tx_digest: TransactionDigest,
        event_seq: u64,
        timestamp_ms: Option<u64>,
        layout: MoveDatatypeLayout,
    ) -> IotaResult<Self> {
        let Event {
            package_id,
            module,
            sender,
            struct_tag: _,
            contents,
        } = event;

        let bcs = BcsEvent::Base64 {
            bcs: contents.to_vec(),
        };

        let move_value = BoundedVisitor::deserialize_value(&contents, &layout.into_layout())
            .map_err(|e| iota_types::error::IotaError::ObjectDeserialization {
                error: e.to_string(),
            })?;
        let (tag, fields) = type_and_fields_from_move_event_data(move_value)?;

        Ok(IotaEvent {
            id: EventID {
                tx_digest,
                event_seq,
            },
            package_id,
            transaction_module: module,
            sender,
            struct_tag: tag,
            parsed_json: fields.into(),
            bcs,
            timestamp_ms,
        })
    }
}

impl Display for IotaEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Text nested too deep to parse is printed as is.
        let parsed_json = &mut Value::try_from(&self.parsed_json)
            .unwrap_or_else(|_| Value::String(self.parsed_json.get().to_owned()));
        bytes_array_to_base64(parsed_json);
        let mut table = json_to_table(parsed_json);
        let style = TableStyle::modern();
        table.collapse().with(style);
        write!(
            f,
            " ┌──\n │ EventID: {}:{}\n │ PackageID: {}\n │ Transaction Module: {}\n │ Sender: {}\n │ EventType: {}\n",
            self.id.tx_digest,
            self.id.event_seq,
            self.package_id,
            self.transaction_module,
            self.sender,
            self.struct_tag
        )?;
        if let Some(ts) = self.timestamp_ms {
            writeln!(f, " │ Timestamp: {ts}\n └──")?;
        }
        writeln!(f, " │ ParsedJSON:")?;
        let table_string = table.to_string();
        let table_rows = table_string.split_inclusive('\n');
        for r in table_rows {
            write!(f, " │   {r}")?;
        }

        write!(f, "\n └──")
    }
}

impl IotaEvent {
    pub fn random_for_testing() -> Self {
        Self {
            id: EventID {
                tx_digest: TransactionDigest::random(),
                event_seq: 0,
            },
            package_id: ObjectId::random(),
            transaction_module: Identifier::from_str("random_for_testing").unwrap(),
            sender: Address::random(),
            struct_tag: StructTag::from_str("0x6666::random_for_testing::RandomForTesting")
                .unwrap(),
            parsed_json: json!({}).into(),
            bcs: BcsEvent::new(vec![]),
            timestamp_ms: None,
        }
    }
}

/// Convert a json array of bytes to Base64
fn bytes_array_to_base64(v: &mut Value) {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => (),
        Value::Array(vals) => {
            if let Some(vals) = vals.iter().map(try_into_byte).collect::<Option<Vec<_>>>() {
                *v = json!(Base64::from_bytes(&vals).encoded())
            } else {
                for val in vals {
                    bytes_array_to_base64(val)
                }
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                bytes_array_to_base64(val)
            }
        }
    }
}

/// Try to convert a json Value object into an u8.
fn try_into_byte(v: &Value) -> Option<u8> {
    let num = v.as_u64()?;
    (num <= 255).then_some(num as u8)
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub enum EventFilter {
    /// Query by sender address.
    Sender(
        #[serde_as(as = "AddressSchema")]
        #[schemars(with = "AddressSchema")]
        Address,
    ),
    /// Return events emitted by the given transaction.
    Transaction(
        /// digest of the transaction, as base-64 encoded string
        #[serde_as(as = "Base58Schema")]
        #[schemars(with = "Base58Schema")]
        TransactionDigest,
    ),
    /// Return events emitted in a specified Package.
    Package(
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        ObjectId,
    ),
    /// Return events emitted in a specified Move module.
    /// If the event is defined in Module A but emitted in a tx with Module B,
    /// query `MoveModule` by module B returns the event.
    /// Query `MoveEventModule` by module A returns the event too.
    MoveModule {
        /// the Move package ID
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        package: ObjectId,
        /// the module name
        #[serde_as(as = "IdentifierSchema")]
        #[schemars(with = "IdentifierSchema")]
        module: Identifier,
    },
    /// Return events with the given Move event struct name (struct tag).
    /// For example, if the event is defined in `0xabcd::MyModule`, and named
    /// `Foo`, then the struct tag is `0xabcd::MyModule::Foo`.
    MoveEventType(
        #[schemars(with = "StructTagSchema")]
        #[serde_as(as = "StructTagSchema")]
        StructTag,
    ),
    /// Return events with the given Move module name where the event struct is
    /// defined. If the event is defined in Module A but emitted in a tx
    /// with Module B, query `MoveEventModule` by module A returns the
    /// event. Query `MoveModule` by module B returns the event too.
    MoveEventModule {
        /// the Move package ID
        #[serde_as(as = "ObjectIdSchema")]
        #[schemars(with = "ObjectIdSchema")]
        package: ObjectId,
        /// the module name
        #[serde_as(as = "IdentifierSchema")]
        #[schemars(with = "IdentifierSchema")]
        module: Identifier,
    },
    MoveEventField {
        path: String,
        value: Value,
    },
    /// Return events emitted in [start_time, end_time] interval
    #[serde(rename_all = "camelCase")]
    TimeRange {
        /// left endpoint of time interval, milliseconds since epoch, inclusive
        #[serde_as(as = "DisplayFromStr")]
        #[schemars(with = "String")]
        start_time: u64,
        /// right endpoint of time interval, milliseconds since epoch, exclusive
        #[serde_as(as = "DisplayFromStr")]
        #[schemars(with = "String")]
        end_time: u64,
    },

    All(Vec<EventFilter>),
    Any(Vec<EventFilter>),
    And(Box<EventFilter>, Box<EventFilter>),
    Or(Box<EventFilter>, Box<EventFilter>),
}

impl EventFilter {
    pub fn and(self, other_filter: EventFilter) -> Self {
        Self::All(vec![self, other_filter])
    }
    pub fn or(self, other_filter: EventFilter) -> Self {
        Self::Any(vec![self, other_filter])
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn event() -> IotaEvent {
        IotaEvent {
            parsed_json: json!({"a": [1, 2, 255], "b": {"c": "x"}, "n": "18446744073709551615"})
                .into(),
            bcs: BcsEvent::new(vec![1, 2, 3]),
            timestamp_ms: Some(7),
            ..IotaEvent::random_for_testing()
        }
    }

    #[test]
    fn parsed_json_text_is_written_as_is() {
        let text = serde_json::to_string(&event()).unwrap();
        assert!(
            text.contains(
                r#","parsedJson":{"a":[1,2,255],"b":{"c":"x"},"n":"18446744073709551615"},"bcsEncoding":"base64","bcs":"AQID","timestampMs":"7"}"#
            ),
            "{text}"
        );
    }

    #[test]
    fn event_reads_back_from_text_bytes_reader_and_value() {
        let event = event();
        let text = serde_json::to_string(&event).unwrap();
        assert_eq!(event, serde_json::from_str::<IotaEvent>(&text).unwrap());
        assert_eq!(
            event,
            serde_json::from_slice::<IotaEvent>(text.as_bytes()).unwrap()
        );
        assert_eq!(
            event,
            serde_json::from_reader::<_, IotaEvent>(text.as_bytes()).unwrap()
        );
        let value = serde_json::from_str::<Value>(&text).unwrap();
        assert_eq!(
            event,
            serde_json::from_value::<IotaEvent>(value.clone()).unwrap()
        );
        assert_eq!(value, serde_json::to_value(&event).unwrap());
    }

    #[test]
    fn page_and_response_read_back_from_text_and_value() {
        let page = EventPage {
            data: vec![event(), event()],
            next_cursor: None,
            has_next_page: false,
            oldest_available_checkpoint: None,
        };
        let text = serde_json::to_string(&page).unwrap();
        let from_text = serde_json::from_str::<EventPage>(&text).unwrap();
        assert_eq!(text, serde_json::to_string(&from_text).unwrap());
        let from_value =
            serde_json::from_value::<EventPage>(serde_json::from_str(&text).unwrap()).unwrap();
        assert_eq!(text, serde_json::to_string(&from_value).unwrap());

        let response = crate::IotaTransactionBlockResponse {
            events: Some(crate::IotaTransactionBlockEvents {
                data: vec![event()],
            }),
            ..crate::IotaTransactionBlockResponse::new(TransactionDigest::random())
        };
        let text = serde_json::to_string(&vec![response]).unwrap();
        let from_text =
            serde_json::from_str::<Vec<crate::IotaTransactionBlockResponse>>(&text).unwrap();
        assert_eq!(text, serde_json::to_string(&from_text).unwrap());
        let from_value = serde_json::from_value::<Vec<crate::IotaTransactionBlockResponse>>(
            serde_json::from_str(&text).unwrap(),
        )
        .unwrap();
        assert_eq!(text, serde_json::to_string(&from_value).unwrap());
    }

    #[test]
    fn parsed_json_keeps_the_text_as_written() {
        let text = r#"{ "a" : 1 }"#;
        assert_eq!(
            text,
            serde_json::from_str::<ParsedJson>(text).unwrap().get()
        );
    }

    #[test]
    fn event_reads_back_through_an_untagged_enum_and_a_flattened_field() {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Reply {
            Event(IotaEvent),
        }

        #[derive(Deserialize)]
        struct Stored {
            #[serde(flatten)]
            event: IotaEvent,
        }

        let event = event();
        let text = serde_json::to_string(&event).unwrap();
        let Reply::Event(from_enum) = serde_json::from_str(&text).unwrap();
        assert_eq!(event, from_enum);
        assert_eq!(event, serde_json::from_str::<Stored>(&text).unwrap().event);
    }

    #[test]
    fn text_nested_past_the_recursion_limit_does_not_parse_and_still_prints() {
        let text = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let event = IotaEvent {
            parsed_json: serde_json::from_str(&text).unwrap(),
            ..IotaEvent::random_for_testing()
        };
        assert!(Value::try_from(&event.parsed_json).is_err());
        assert!(event.to_string().contains(&text));
    }

    #[test]
    fn bcs_event_test() {
        let bytes = vec![0, 1, 2, 3, 4];
        let untagged_base58 = r#"{"bcs":"12VfUX"}"#;
        let tagged_base58 = r#"{"bcsEncoding":"base58","bcs":"12VfUX"}"#;
        let tagged_base64 = r#"{"bcsEncoding":"base64","bcs":"AAECAwQ="}"#;

        assert_eq!(
            bytes,
            serde_json::from_str::<BcsEvent>(untagged_base58)
                .unwrap()
                .into_bytes()
        );
        assert_eq!(
            bytes,
            serde_json::from_str::<BcsEvent>(tagged_base58)
                .unwrap()
                .into_bytes()
        );
        assert_eq!(
            bytes,
            serde_json::from_str::<BcsEvent>(tagged_base64)
                .unwrap()
                .into_bytes()
        );

        // Roundtrip base64
        let event = serde_json::from_str::<BcsEvent>(tagged_base64).unwrap();
        let json = serde_json::to_string(&event).unwrap();
        let from_json = serde_json::from_str::<BcsEvent>(&json).unwrap();
        assert_eq!(event, from_json);

        // Roundtrip base58
        let event = serde_json::from_str::<BcsEvent>(tagged_base58).unwrap();
        let json = serde_json::to_string(&event).unwrap();
        let from_json = serde_json::from_str::<BcsEvent>(&json).unwrap();
        assert_eq!(event, from_json);
    }
}
