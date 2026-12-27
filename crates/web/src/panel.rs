//! Project agent panel sections into the generated wire messages. Panel tools
//! and saved sections keep their original JSON values.

use bruh_agents::{Agents, PanelSection};
use buffa_types::google::protobuf::{ListValue, Struct, Value as ProtoValue};
use serde_json::{Map, Value};

use crate::proto::bruh::web::v1 as pb;
use pb::{__buffa::oneof::panel_block::Kind, panel_step::State, panel_table::Align};

pub(crate) fn to_proto(agents: &Agents) -> pb::Panel {
    pb::Panel {
        sections: agents.panel().into_iter().map(section).collect(),
        ..Default::default()
    }
}

fn section(section: PanelSection) -> pb::PanelSection {
    pb::PanelSection {
        id: section.id,
        agent: section.agent,
        title: section.title,
        badge: section.badge.as_ref().and_then(badge).into(),
        blocks: section.blocks.iter().filter_map(block).collect(),
        updated_at: section.updated_at,
        ..Default::default()
    }
}

fn badge(badge: &Value) -> Option<pb::PanelBadge> {
    Some(pb::PanelBadge {
        text: string(badge, "text")?,
        tone: tone(badge).into(),
        ..Default::default()
    })
}

// Tool input is validated when written, but saved sections can outlive that
// schema. Skip unreadable blocks or rows without losing the rest of the panel.
fn block(block: &Value) -> Option<pb::PanelBlock> {
    let kind: Kind = match block.get("type")?.as_str()? {
        "checklist" => pb::PanelChecklist {
            items: entries(&block["items"], |item| {
                Some(pb::PanelStep {
                    text: string(item, "text")?,
                    state: state(&item["state"]).into(),
                    note: string(item, "note"),
                    ..Default::default()
                })
            })?,
            ..Default::default()
        }
        .into(),
        "progress" => pb::PanelProgress {
            label: string(block, "label")?,
            value: block["value"].as_f64()?,
            max: block["max"].as_f64().filter(|max| *max > 0.0)?,
            note: string(block, "note"),
            tone: tone(block).into(),
            ..Default::default()
        }
        .into(),
        "stats" => pb::PanelStats {
            items: entries(&block["items"], |item| {
                Some(pb::PanelStat {
                    label: string(item, "label")?,
                    value: string(item, "value")?,
                    tone: tone(item).into(),
                    ..Default::default()
                })
            })?,
            ..Default::default()
        }
        .into(),
        "fields" => pb::PanelFields {
            rows: entries(&block["rows"], |field| {
                Some(pb::PanelField {
                    label: string(field, "label")?,
                    value: string(field, "value")?,
                    tone: tone(field).into(),
                    mono: field["mono"].as_bool().unwrap_or_default(),
                    ..Default::default()
                })
            })?,
            ..Default::default()
        }
        .into(),
        "list" => pb::PanelList {
            items: entries(&block["items"], |item| {
                Some(pb::PanelListItem {
                    text: string(item, "text")?,
                    tone: tone(item).into(),
                    note: string(item, "note"),
                    ..Default::default()
                })
            })?,
            ..Default::default()
        }
        .into(),
        "text" => pb::PanelText {
            text: string(block, "text")?,
            ..Default::default()
        }
        .into(),
        "table" => pb::PanelTable {
            columns: strings(&block["columns"])?,
            rows: entries(&block["rows"], |row| {
                Some(pb::PanelTableRow {
                    cells: strings(row)?,
                    ..Default::default()
                })
            })?,
            align: block["align"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|column| align(column).into())
                .collect(),
            ..Default::default()
        }
        .into(),
        "widget" => pb::PanelWidget {
            id: string(block, "id")?,
            data: widget_struct(block["data"].as_object()?, WIDGET_DEPTH_BUDGET).into(),
            title: string(block, "title"),
            ..Default::default()
        }
        .into(),
        _ => return None,
    };
    Some(pb::PanelBlock {
        kind: Some(kind),
        ..Default::default()
    })
}

fn string(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(str::to_owned)
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn entries<T>(value: &Value, convert: impl FnMut(&Value) -> Option<T>) -> Option<Vec<T>> {
    Some(value.as_array()?.iter().filter_map(convert).collect())
}

fn tone(value: &Value) -> pb::PanelTone {
    match value["tone"].as_str() {
        Some("neutral") => pb::PanelTone::Neutral,
        Some("good") => pb::PanelTone::Good,
        Some("warn") => pb::PanelTone::Warn,
        Some("bad") => pb::PanelTone::Bad,
        Some("info") => pb::PanelTone::Info,
        _ => pb::PanelTone::Unspecified,
    }
}

fn state(value: &Value) -> State {
    match value.as_str() {
        Some("todo") => State::Todo,
        Some("doing") => State::Doing,
        Some("done") => State::Done,
        Some("failed") => State::Failed,
        Some("skipped") => State::Skipped,
        _ => State::Unspecified,
    }
}

fn align(value: &Value) -> Align {
    match value.as_str() {
        Some("left") => Align::Left,
        Some("right") => Align::Right,
        _ => Align::Unspecified,
    }
}

// A snapshot is one level deeper than a panel update. Allow for every outer
// message: WatchResponse → Snapshot → Panel → PanelSection → PanelBlock → PanelWidget → Struct.
// Keep the widget's identity but omit data that would fail wire decoding.
const WIDGET_DEPTH_BUDGET: u32 = buffa::RECURSION_LIMIT - 7;

fn widget_struct(object: &Map<String, Value>, remaining: u32) -> Option<Struct> {
    let mut result = Struct::new();
    for (key, value) in object {
        // A Struct field is a map-entry message containing a Value message.
        result.insert(key, widget_value(value, remaining.checked_sub(2)?)?);
    }
    Some(result)
}

fn widget_value(value: &Value, remaining: u32) -> Option<ProtoValue> {
    Some(match value {
        Value::Null => ProtoValue::null(),
        Value::Bool(value) => (*value).into(),
        Value::Number(number) => number.as_f64()?.into(),
        Value::String(value) => value.as_str().into(),
        Value::Array(values) => {
            let remaining = remaining.checked_sub(1)?; // ListValue
            let mut list = ListValue::default();
            for value in values {
                list.values
                    .push(widget_value(value, remaining.checked_sub(1)?)?);
            }
            list.into()
        }
        Value::Object(object) => widget_struct(object, remaining.checked_sub(1)?)?.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_panel_input_keeps_readable_blocks_and_enum_positions() {
        let saved = serde_json::from_str(
            r#"{
            "id": "old", "agent": "helper", "title": "Old panel", "badge": false,
            "updated_at": 42,
            "blocks": [
                null,
                {"type": "unrecognized", "text": "skip"},
                {"type": "text", "text": []},
                {"type": "checklist", "items": [null, {"text": "Step", "state": "waiting"}]},
                {"type": "table", "columns": ["Left", "Right"], "rows": [[null, "bad cell"],
                    ["valid", "row"]], "align": ["center", "right"]},
                {"type": "progress", "label": "old", "value": 1, "max": 2, "tone": "mystery"}
            ]
        }"#,
        )
        .unwrap();
        let converted = section(saved);
        assert_eq!(converted.agent, "helper");
        assert_eq!(converted.updated_at, 42);
        assert!(converted.badge.is_unset());
        let kinds: Vec<_> = converted
            .blocks
            .iter()
            .filter_map(|block| block.kind.as_ref())
            .collect();
        let [
            Kind::Checklist(checklist),
            Kind::Table(table),
            Kind::Progress(progress),
        ] = kinds.as_slice()
        else {
            panic!("expected only readable blocks")
        };
        assert_eq!(checklist.items.len(), 1);
        assert_eq!(checklist.items[0].state, State::Unspecified);
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.rows[0].cells, ["valid", "row"]);
        assert_eq!(table.align, [Align::Unspecified, Align::Right]);
        assert_eq!(progress.tone, pb::PanelTone::Unspecified);
    }
}
