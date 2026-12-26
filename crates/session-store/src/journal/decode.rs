//! A fast path for decoding the records this codec writes.
//!
//! The derived decoders are correct but slow on the shapes that dominate a long
//! journal. `StoredItem` is untagged and `Item` is internally tagged, so serde
//! buffers every item into an intermediate tree, copying each string, and then
//! decodes the variant from that tree. Records written here always put their tag
//! first (`kind` before `data`, `type` before an item's fields), and in that
//! shape the variant can be decoded straight from the input.
//!
//! This path is only an optimisation. It accepts a subset of what the derived
//! decoders accept and builds exactly what they would build. Anything else,
//! including every malformed record, is decoded again by the derived decoders,
//! whose answer or error is the authoritative one.

use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use bruh_core::item::MessageOrigin;
use bruh_core::{Item, Opaque, Role, Synthetic};
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};

use super::{PluginTag, Record, StoredItem};

pub(super) fn record(line: &[u8]) -> serde_json::Result<Record> {
    match serde_json::from_slice::<Fast<Record>>(line) {
        Ok(Fast(record)) => Ok(record),
        Err(_) => serde_json::from_slice(line),
    }
}

/// A value decoded by the fast path.
struct Fast<T>(T);

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RecordField {
    Kind,
    Data,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Item,
    Batch,
    Usage,
    AuxiliaryUsage,
    Auxiliary,
    Execution,
    Compacted,
    Durable,
}

impl<'de> Deserialize<'de> for Fast<Record> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(Tagged::<Record>(PhantomData))
    }
}

impl<'de> Deserialize<'de> for Fast<StoredItem> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(Tagged::<StoredItem>(PhantomData))
    }
}

impl<'de> Deserialize<'de> for Fast<Item> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(Tagged::<Item>(PhantomData))
    }
}

/// Visits a map whose first key is its tag.
struct Tagged<T>(PhantomData<T>);

fn not_fast<E: de::Error>() -> E {
    E::custom("not in the journal's own field order")
}

impl<'de> Visitor<'de> for Tagged<Record> {
    type Value = Fast<Record>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a journal record with its kind first")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if !matches!(map.next_key()?, Some(RecordField::Kind)) {
            return Err(not_fast());
        }
        let kind: Kind = map.next_value()?;
        if !matches!(map.next_key()?, Some(RecordField::Data)) {
            return Err(not_fast());
        }
        let record = match kind {
            Kind::Item => Record::Item(map.next_value::<Fast<StoredItem>>()?.0),
            Kind::Batch => Record::Batch(
                map.next_value::<Vec<Fast<Record>>>()?
                    .into_iter()
                    .map(|record| record.0)
                    .collect(),
            ),
            Kind::Usage => Record::Usage(map.next_value()?),
            Kind::AuxiliaryUsage => Record::AuxiliaryUsage(map.next_value()?),
            Kind::Auxiliary => Record::Auxiliary(map.next_value()?),
            Kind::Execution => Record::Execution(map.next_value()?),
            Kind::Durable => Record::Durable(map.next_value()?),
            Kind::Compacted => Record::Compacted(
                map.next_value::<Vec<Fast<Item>>>()?
                    .into_iter()
                    .map(|item| item.0)
                    .collect(),
            ),
        };
        if map.next_key::<RecordField>()?.is_some() {
            return Err(not_fast());
        }
        Ok(Fast(record))
    }
}

#[derive(Deserialize)]
#[serde(field_identifier)]
enum TypeField {
    #[serde(rename = "type")]
    Type,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ItemType {
    Message,
    Reasoning,
    ToolCall,
    ToolResult,
    Plugin,
}

/// Reads the tag, leaving the rest of the map for the variant's fields.
fn item_type<'de, A: MapAccess<'de>>(map: &mut A) -> Result<ItemType, A::Error> {
    if !matches!(map.next_key()?, Some(TypeField::Type)) {
        return Err(not_fast());
    }
    map.next_value()
}

impl<'de> Visitor<'de> for Tagged<StoredItem> {
    type Value = Fast<StoredItem>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a journal item with its type first")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let tag = item_type(&mut map)?;
        let rest = MapAccessDeserializer::new(map);
        Ok(Fast(match tag {
            ItemType::Plugin => {
                let fields = PluginFields::deserialize(rest)?;
                StoredItem::Plugin {
                    tag: PluginTag::Plugin,
                    plugin: fields.plugin,
                    version: fields.version,
                    payload: fields.payload,
                }
            }
            tag => StoredItem::Conversation(Box::new(conversation(tag, rest)?)),
        }))
    }
}

impl<'de> Visitor<'de> for Tagged<Item> {
    type Value = Fast<Item>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an item with its type first")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let tag = item_type(&mut map)?;
        Ok(Fast(conversation(tag, MapAccessDeserializer::new(map))?))
    }
}

/// The variant's remaining fields, decoded with the same field attributes as
/// `Item`. Constructing each variant in full means a field added to `Item` does
/// not compile here until it is decoded here too.
fn conversation<'de, A: MapAccess<'de>>(
    tag: ItemType,
    rest: MapAccessDeserializer<A>,
) -> Result<Item, A::Error> {
    Ok(match tag {
        ItemType::Message => {
            let f = MessageFields::deserialize(rest)?;
            unrepeated(f.repeated_type)?;
            Item::Message {
                role: f.role,
                text: f.text,
                origin: f.origin,
                opaque: f.opaque,
            }
        }
        ItemType::Reasoning => {
            let f = ReasoningFields::deserialize(rest)?;
            unrepeated(f.repeated_type)?;
            Item::Reasoning {
                text: f.text,
                opaque: f.opaque,
            }
        }
        ItemType::ToolCall => {
            let f = ToolCallFields::deserialize(rest)?;
            unrepeated(f.repeated_type)?;
            Item::ToolCall {
                id: f.id,
                name: f.name,
                args: f.args,
                opaque: f.opaque,
            }
        }
        ItemType::ToolResult => {
            let f = ToolResultFields::deserialize(rest)?;
            unrepeated(f.repeated_type)?;
            bruh_core::tool::validate_result_body(f.output_kind, &f.output, &f.metadata)
                .map_err(de::Error::custom)?;
            Item::ToolResult {
                id: f.id,
                output: f.output.into(),
                output_kind: f.output_kind,
                metadata: f.metadata,
                elapsed: f.elapsed,
                is_error: f.is_error,
                presentation: None,
                synthetic: f.synthetic,
                images: Vec::new(),
            }
        }
        ItemType::Plugin => return Err(not_fast()),
    })
}

/// An internally tagged enum rejects a repeated tag; these fields would not.
fn unrepeated<E: de::Error>(repeated: bool) -> Result<(), E> {
    if repeated { Err(not_fast()) } else { Ok(()) }
}

/// Whether a key was present at all, whatever its value (`null` included).
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(deserializer).map(|_| true)
}

#[derive(Deserialize)]
struct MessageFields {
    role: Role,
    text: String,
    #[serde(default)]
    origin: Option<MessageOrigin>,
    #[serde(default)]
    opaque: Option<Opaque>,
    #[serde(rename = "type", default, deserialize_with = "present")]
    repeated_type: bool,
}

#[derive(Deserialize)]
struct ReasoningFields {
    #[serde(default)]
    text: String,
    #[serde(default)]
    opaque: Option<Opaque>,
    #[serde(rename = "type", default, deserialize_with = "present")]
    repeated_type: bool,
}

#[derive(Deserialize)]
struct ToolCallFields {
    id: String,
    name: String,
    args: String,
    #[serde(default)]
    opaque: Option<Opaque>,
    #[serde(rename = "type", default, deserialize_with = "present")]
    repeated_type: bool,
}

#[derive(Deserialize)]
struct ToolResultFields {
    id: String,
    output: String,
    #[serde(default)]
    output_kind: bruh_core::tool::OutputKind,
    #[serde(default)]
    metadata: bruh_core::tool::ResultMetadata,
    #[serde(default)]
    elapsed: Option<Duration>,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    synthetic: Option<Synthetic>,
    #[serde(rename = "type", default, deserialize_with = "present")]
    repeated_type: bool,
}

/// `deny_unknown_fields`, like `StoredItem::Plugin`; a repeated `type` is unknown.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginFields {
    plugin: String,
    version: u32,
    payload: serde_json::Value,
}

/// The fast path alone, without falling back.
#[cfg(test)]
pub(super) fn fast_only(line: &[u8]) -> serde_json::Result<Record> {
    serde_json::from_slice::<Fast<Record>>(line).map(|fast| fast.0)
}
