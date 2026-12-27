//! The session panel: sections agents publish to keep the human posted
//! (`docs/specs/panel.md`). Each agent owns the sections it publishes, by id;
//! the host stamps who published one and when. The blocks are a closed
//! vocabulary of data, never markup, so every frontend draws them its own way.
//! The panel lives beside the agents' manifest, as `panel.json`, so it is
//! back when the session is.

use std::path::Path;

use async_trait::async_trait;
use bruh_core::execution::validation;
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Agents, Life, ROOT, check_life};

/// The operations' names: per agent, never copied to another.
pub(crate) const NAMES: [&str; 5] = [
    "panel.set",
    "panel.patch",
    "panel.remove",
    "panel.clear",
    "panel.list",
];

/// Sections one agent may have at once.
pub const MAX_SECTIONS_PER_AGENT: usize = 12;
/// Sections the whole panel may have at once.
pub const MAX_SECTIONS: usize = 64;
/// One section's size, as JSON.
pub const MAX_SECTION_BYTES: usize = 16 * 1024;

const FILE: &str = "panel.json";

/// The web panel's default width, for the descriptions.
const DEFAULT_WIDTH_PX: u32 = 340;

/// Where a frontend shows the panel ([`crate::Agents::set_panel_view`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub open: bool,
    /// The panel's width in CSS pixels.
    pub width_px: u32,
}

impl View {
    /// What a section's blocks get of the panel's width: its scroll padding,
    /// the card's border and padding, and the blocks' padding taken off.
    fn content_px(self) -> u32 {
        self.width_px.saturating_sub(56)
    }

    /// The room as an agent plans with it: pixels, and characters of body
    /// text per line (12.5 px proportional text, about 6.5 px a character).
    fn describe(self) -> Value {
        let content = self.content_px();
        json!({
            "open": self.open,
            "width_px": self.width_px,
            "content_px": content,
            "chars_per_line": content * 2 / 13,
        })
    }
}

/// One published section as stored in panel.json. The host converts it to a
/// typed protocol message for frontends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Section {
    pub id: String,
    /// The agent that published it.
    pub agent: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<Value>,
    pub blocks: Vec<Value>,
    /// When it was last published, Unix milliseconds.
    pub updated_at: u64,
}

pub(crate) fn read(dir: &Path) -> anyhow::Result<Vec<Section>> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// Replace the file atomically. Not synced: losing the last update in a
/// crash is fine for what is a progress report.
pub(crate) fn write(dir: &Path, sections: &[Section]) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(sections)?)?;
    std::fs::rename(&tmp, dir.join(FILE))?;
    Ok(())
}

fn tone() -> Value {
    json!({"enum": ["neutral", "good", "warn", "bad", "info"]})
}

fn text(max: usize) -> Value {
    json!({"type": "string", "maxLength": max})
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
}

fn items(item: Value, max: usize) -> Value {
    json!({"type": "array", "items": item, "maxItems": max})
}

fn badge() -> Value {
    object(
        json!({"text": {"type": "string", "minLength": 1, "maxLength": 40}, "tone": tone()}),
        &["text"],
    )
}

/// One block: what it is, then its data.
pub(crate) fn block() -> Value {
    let kind = |name: &str| json!({"const": name});
    json!({"oneOf": [
        object(json!({"type": kind("checklist"), "items": items(object(json!({
            "text": text(300),
            "state": {"enum": ["todo", "doing", "done", "failed", "skipped"]},
            "note": text(120)}), &["text", "state"]), 40)}), &["type", "items"]),
        object(json!({"type": kind("progress"), "label": text(120), "value": {"type": "number"},
            "max": {"type": "number", "exclusiveMinimum": 0}, "note": text(200), "tone": tone()}),
            &["type", "label", "value", "max"]),
        object(json!({"type": kind("stats"), "items": items(object(json!({
            "label": text(40), "value": text(40), "tone": tone()}), &["label", "value"]), 8)}),
            &["type", "items"]),
        object(json!({"type": kind("fields"), "rows": items(object(json!({
            "label": text(60), "value": text(300), "tone": tone(), "mono": {"type": "boolean"}}),
            &["label", "value"]), 24)}), &["type", "rows"]),
        object(json!({"type": kind("list"), "items": items(object(json!({
            "text": text(400), "tone": tone(), "note": text(160)}), &["text"]), 40)}),
            &["type", "items"]),
        object(json!({"type": kind("text"), "text": text(2000)}), &["type", "text"]),
        object(json!({"type": kind("widget"),
            "id": {"type": "string", "pattern": "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
                "description": "A published widget's id (the widgets tool)."},
            "data": {"type": "object", "description": "The widget's JSON input; patch it to update the widget in place. Keep nesting shallow (at most 30 levels) so the panel can display it."},
            "title": text(120)}), &["type", "id", "data"]),
        object(json!({"type": kind("table"),
            "columns": items(text(60), 8),
            "rows": items(items(text(120), 8), 40),
            "align": items(json!({"enum": ["left", "right"]}), 8)}), &["type", "columns", "rows"]),
    ]})
}

fn id() -> Value {
    json!({"type": "string", "pattern": "^[A-Za-z0-9_.-]{1,64}$",
        "description": "Your key for the section: letters, digits, _ . -"})
}

fn title() -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": 120})
}

fn receipt() -> Value {
    let view = object(
        json!({"open": {"type": "boolean"}, "width_px": {"type": "integer"},
            "content_px": {"type": "integer"}, "chars_per_line": {"type": "integer"}}),
        &["open", "width_px", "content_px", "chars_per_line"],
    );
    object(
        json!({"id": {"type": "string"}, "agent": {"type": "string"}, "updated_at": {"type": "integer"},
            "view": {"oneOf": [view, {"type": "null"}]}}),
        &["id", "agent", "updated_at", "view"],
    )
}

#[derive(Clone, Copy)]
enum Kind {
    Set,
    Patch,
    Remove,
    Clear,
    List,
}

const BLOCKS: &str = "Block types: checklist {items: [{text, state: todo|doing|done|failed|skipped, note?}]}, \
    progress {label, value, max, note?, tone?}, stats {items: [{label, value, tone?}]}, \
    fields {rows: [{label, value, tone?, mono?}]}, list {items: [{text, tone?, note?}]}, \
    text {text} (only **bold** and `code`), table {columns, rows, align?}, \
    widget {id, data, title?}: a published widget (the widgets tool) drawn in the panel with \
    data as its input. Patching displayable data updates it in place. Use arrays for order; \
    object keys are unordered. Deep input can save but leave the widget unavailable. \
    Design a panel widget for the column's width (view.content_px) with a transparent \
    background; @media (prefers-color-scheme: dark) follows the app's theme; it grows to its \
    content's height. \
    Tones: neutral, good, warn, bad, info.";

impl Kind {
    fn definition(self) -> ToolDef {
        let (name, description, parameters) = match self {
            Kind::Set => (
                "panel.set",
                format!(
                    "Publish a section to the session panel: a narrow column beside the \
                     conversation in the web or full-screen terminal UI where the user follows progress (plans, counts, \
                     findings). Use it whenever the user asks to be kept posted or to keep an \
                     eye on something, and for work of several steps: publish a checklist or \
                     progress section first, then patch it as each step finishes, rather than \
                     reporting progress only in messages. Sections are yours, by id: setting an \
                     id again replaces that section. Keep sections short and current; update them as work moves \
                     (panel.patch) rather than adding new ones. The column is about \
                     {DEFAULT_WIDTH_PX} px wide, about 44 characters of text per line: titles \
                     under 30 characters, notes a few words, tables at most 3 short columns; \
                     put detail in the conversation, not the panel. The result's view says the \
                     last reported web panel size (null until reported; terminals do not report). {BLOCKS}"
                ),
                object(
                    json!({"id": id(), "title": title(), "badge": badge(),
                        "blocks": items(block(), 24)}),
                    &["id", "title", "blocks"],
                ),
            ),
            Kind::Patch => (
                "panel.patch",
                "Change part of one of your sections without resending it: its title, its badge \
                 (null removes it), all of its blocks, or one block by index."
                    .to_string(),
                object(
                    json!({"id": id(), "title": title(),
                        "badge": {"oneOf": [badge(), {"type": "null"}]},
                        "blocks": items(block(), 24),
                        "block": object(json!({"index": {"type": "integer", "minimum": 0}, "value": block()}),
                            &["index", "value"])}),
                    &["id"],
                ),
            ),
            Kind::Remove => (
                "panel.remove",
                "Remove one of your sections. The root agent may name another agent's section \
                 with agent."
                    .to_string(),
                object(
                    json!({"id": id(), "agent": {"type": "string", "minLength": 1}}),
                    &["id"],
                ),
            ),
            Kind::Clear => (
                "panel.clear",
                "Remove all of your sections.".to_string(),
                object(json!({}), &[]),
            ),
            Kind::List => (
                "panel.list",
                "List the panel's sections, every agent's or one agent's: id, agent, title, \
                 updated_at (Unix ms)."
                    .to_string(),
                object(json!({"agent": {"type": "string", "minLength": 1}}), &[]),
            ),
        };
        ToolDef {
            name: name.into(),
            description,
            parameters,
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        }
    }

    fn output(self) -> Value {
        match self {
            Kind::Set | Kind::Patch => receipt(),
            Kind::Remove => object(json!({"removed": {"type": "boolean"}}), &["removed"]),
            Kind::Clear => object(json!({"removed": {"type": "integer"}}), &["removed"]),
            Kind::List => json!({"type": "array", "items": receipt_with_title()}),
        }
    }
}

fn receipt_with_title() -> Value {
    object(
        json!({"id": {"type": "string"}, "agent": {"type": "string"}, "title": {"type": "string"},
            "updated_at": {"type": "integer"}}),
        &["id", "agent", "title", "updated_at"],
    )
}

/// One agent's panel operations.
pub(crate) struct PanelOp {
    agents: Agents,
    me: String,
    life: Option<Life>,
    kind: Kind,
}

/// `me`'s panel operations, to register beside its `agents.*`.
pub(crate) fn operations(agents: &Agents, me: &str, life: Option<Life>) -> Vec<(PanelOp, ToolDef)> {
    [
        Kind::Set,
        Kind::Patch,
        Kind::Remove,
        Kind::Clear,
        Kind::List,
    ]
    .into_iter()
    .map(|kind| {
        (
            PanelOp {
                agents: agents.clone(),
                me: me.to_string(),
                life,
                kind,
            },
            kind.definition(),
        )
    })
    .collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl PanelOp {
    fn apply(&self, args: &Value) -> Result<Value, String> {
        validation::validate(&self.kind.definition().parameters, args)?;
        let shared = &self.agents.shared;
        let _saving = shared.panel_save.lock().unwrap();
        let mut table = shared.table.lock().unwrap();
        check_life(&table, &self.me, self.life).map_err(|error| error.to_string())?;
        let id = args["id"].as_str().unwrap_or_default();
        let panel = &mut table.panel;
        let mine = |s: &Section, me: &str| s.agent == me && s.id == id;
        let view = shared.panel_view.lock().unwrap().map(View::describe);
        let value = match self.kind {
            Kind::List => {
                let only = args["agent"].as_str();
                let list: Vec<Value> = panel
                    .iter()
                    .filter(|s| only.is_none_or(|a| a == s.agent))
                    .map(|s| json!({"id": s.id, "agent": s.agent, "title": s.title, "updated_at": s.updated_at}))
                    .collect();
                return Ok(Value::Array(list));
            }
            Kind::Set => {
                let section = Section {
                    id: id.to_string(),
                    agent: self.me.clone(),
                    title: args["title"].as_str().unwrap_or_default().to_string(),
                    badge: args.get("badge").cloned(),
                    blocks: args["blocks"].as_array().cloned().unwrap_or_default(),
                    updated_at: now_ms(),
                };
                fits(&section)?;
                match panel.iter_mut().find(|s| mine(s, &self.me)) {
                    Some(old) => *old = section.clone(),
                    None => {
                        if panel.iter().filter(|s| s.agent == self.me).count()
                            >= MAX_SECTIONS_PER_AGENT
                        {
                            return Err(format!(
                                "you have {MAX_SECTIONS_PER_AGENT} sections already; replace or remove one"
                            ));
                        }
                        if panel.len() >= MAX_SECTIONS {
                            return Err(format!("the panel is full ({MAX_SECTIONS} sections)"));
                        }
                        panel.push(section.clone());
                    }
                }
                json!({"id": section.id, "agent": section.agent, "updated_at": section.updated_at, "view": view})
            }
            Kind::Patch => {
                let Some(old) = panel.iter().find(|s| mine(s, &self.me)) else {
                    return Err(format!("you have no section `{id}`; panel.set creates it"));
                };
                let mut section = old.clone();
                if let Some(title) = args["title"].as_str() {
                    section.title = title.to_string();
                }
                match args.get("badge") {
                    Some(Value::Null) => section.badge = None,
                    Some(badge) => section.badge = Some(badge.clone()),
                    None => {}
                }
                if let Some(blocks) = args["blocks"].as_array() {
                    section.blocks = blocks.clone();
                }
                if let Some(one) = args.get("block") {
                    let index = one["index"].as_u64().unwrap_or_default() as usize;
                    let len = section.blocks.len();
                    let slot = section.blocks.get_mut(index).ok_or_else(|| {
                        format!("block {index} does not exist; section `{id}` has {len}")
                    })?;
                    *slot = one["value"].clone();
                }
                section.updated_at = now_ms();
                fits(&section)?;
                let receipt = json!({"id": section.id, "agent": section.agent, "updated_at": section.updated_at, "view": view});
                *panel
                    .iter_mut()
                    .find(|s| mine(s, &self.me))
                    .expect("found above") = section;
                receipt
            }
            Kind::Remove => {
                let owner = args["agent"].as_str().unwrap_or(&self.me).to_string();
                if owner != self.me && self.me != ROOT {
                    return Err("only the root agent may remove another agent's section".into());
                }
                let before = panel.len();
                panel.retain(|s| !(s.agent == owner && s.id == id));
                let removed = panel.len() != before;
                if !removed {
                    return Ok(json!({"removed": false}));
                }
                json!({"removed": true})
            }
            Kind::Clear => {
                let before = panel.len();
                panel.retain(|s| s.agent != self.me);
                let removed = before - panel.len();
                if removed == 0 {
                    return Ok(json!({"removed": 0}));
                }
                json!({"removed": removed})
            }
        };
        let saved = table.dir.clone().map(|dir| (dir, table.panel.clone()));
        drop(table);
        if let Some((dir, sections)) = saved
            && let Err(error) = write(&dir, &sections)
        {
            eprintln!("panel: could not save {}: {error:#}", dir.display());
        }
        shared.panel_changed.send_modify(|n| *n = n.wrapping_add(1));
        Ok(value)
    }
}

fn fits(section: &Section) -> Result<(), String> {
    let size = serde_json::to_vec(section)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if size > MAX_SECTION_BYTES {
        return Err(format!(
            "section `{}` is {size} bytes; the limit is {MAX_SECTION_BYTES}",
            section.id
        ));
    }
    Ok(())
}

#[async_trait]
impl Tool for PanelOp {
    fn output_schema(&self) -> Option<Value> {
        Some(self.kind.output())
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        let args = if args.is_null() { json!({}) } else { args };
        match self.apply(&args) {
            Ok(value) => ToolOut::Done(Done::json(value)),
            Err(error) => ToolOut::err(error),
        }
    }
}

/// `me`'s operation `op`, called from native code.
pub(crate) fn call(
    agents: &Agents,
    me: &str,
    life: Option<Life>,
    op: &str,
    args: Value,
) -> Result<Value, String> {
    let (op, _) = operations(agents, me, life)
        .into_iter()
        .find(|(_, def)| def.name.strip_prefix("panel.") == Some(op))
        .ok_or_else(|| format!("no panel operation `{op}`"))?;
    op.apply(&if args.is_null() { json!({}) } else { args })
}

/// The panel as it is, for a frontend.
pub(crate) fn snapshot(agents: &Agents) -> Vec<Section> {
    agents.shared.table.lock().unwrap().panel.clone()
}

/// Load the panel of the session whose agents live in `dir`, and why not.
/// An unreadable panel starts empty: it is a report, not a record.
pub(crate) fn load(dir: Option<&Path>) -> (Vec<Section>, Option<String>) {
    let Some(dir) = dir else {
        return (Vec::new(), None);
    };
    match read(dir) {
        Ok(sections) => (sections, None),
        Err(error) => (
            Vec::new(),
            Some(format!(
                "panel: could not read {}: {error:#}",
                dir.display()
            )),
        ),
    }
}
