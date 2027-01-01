//! Completed Responses snapshots, keyed by output/content index. Deltas are
//! retained only to avoid displaying a completed snapshot twice, never to build
//! executable items. Empty terminal output arrays are normal on the Codex wire.

use super::*;

#[derive(Default)]
pub(super) struct Snapshots {
    items: BTreeMap<u64, Value>,
    parts: BTreeMap<u64, BTreeMap<u64, Value>>,
    displayed: BTreeMap<(u64, u64), String>,
    identities: BTreeMap<u64, String>,
    delivered_through: Option<(u64, u64)>,
    unkeyed_delivery: bool,
}

impl Snapshots {
    fn index(&self, event: &Value) -> Option<u64> {
        event
            .get("output_index")
            .and_then(Value::as_u64)
            .or_else(|| {
                let id = event.get("item_id")?.as_str()?;
                self.items.iter().find_map(|(index, item)| {
                    (item.get("id").and_then(Value::as_str) == Some(id)).then_some(*index)
                })
            })
    }

    fn bind_identity(&mut self, index: u64, id: Option<&str>) -> Result<()> {
        if let Some(id) = id {
            anyhow::ensure!(
                self.identities
                    .iter()
                    .all(|(at, old)| *at == index || old != id),
                "codex: conflicting output item identity"
            );
            if let Some(old) = self.identities.get(&index) {
                anyhow::ensure!(old == id, "codex: conflicting output item identity");
            } else {
                self.identities.insert(index, id.into());
            }
        }
        Ok(())
    }

    pub(super) fn delta(&mut self, event: &Value, text: &str) -> Result<()> {
        let index = event
            .get("output_index")
            .and_then(Value::as_u64)
            .context("codex: malformed text delta: missing or invalid output_index")?;
        let content = event
            .get("content_index")
            .and_then(Value::as_u64)
            .context("codex: malformed text delta: missing or invalid content_index")?;
        if let Some(id) = event.get("item_id") {
            anyhow::ensure!(
                id.is_string(),
                "codex: malformed text delta: invalid item_id"
            );
        }
        self.bind_identity(index, event.get("item_id").and_then(Value::as_str))?;
        self.displayed
            .entry((index, content))
            .or_default()
            .push_str(text);
        Ok(())
    }

    pub(super) fn note_delivery(&mut self, event: &Value) {
        if let Some(index) = event.get("output_index").and_then(Value::as_u64) {
            let part = event
                .get("content_index")
                .or_else(|| event.get("summary_index"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let position = (index, part);
            self.delivered_through = Some(
                self.delivered_through
                    .map_or(position, |old| old.max(position)),
            );
        } else {
            self.unkeyed_delivery = true;
        }
    }

    pub(super) fn part(&mut self, event: &Value, part: Value) -> Result<()> {
        if let Some(index) = event.get("output_index") {
            anyhow::ensure!(
                index.is_u64(),
                "codex: malformed completed content: invalid output_index"
            );
        }
        if let Some(id) = event.get("item_id") {
            anyhow::ensure!(
                id.is_string(),
                "codex: malformed completed content: invalid item_id"
            );
        }
        let index = self
            .index(event)
            .context("codex: malformed completed content: missing output_index/item_id")?;
        let content = event
            .get("content_index")
            .and_then(Value::as_u64)
            .context("codex: malformed completed content: missing content_index")?;
        self.bind_identity(index, event.get("item_id").and_then(Value::as_str))?;
        let parts = self.parts.entry(index).or_default();
        if let Some(old) = parts.get(&content) {
            parts.insert(content, merge_part(old, &part)?);
        } else {
            parts.insert(content, part);
        }
        Ok(())
    }

    pub(super) fn item(&mut self, index: Option<u64>, item: &Value) -> Result<()> {
        let id = item.get("id").and_then(Value::as_str);
        let existing_index = id.and_then(|id| {
            self.items.iter().find_map(|(index, old)| {
                (old.get("id").and_then(Value::as_str) == Some(id)).then_some(*index)
            })
        });
        if let (Some(index), Some(existing)) = (index, existing_index) {
            anyhow::ensure!(index == existing, "codex: conflicting output item identity");
        }
        let index = match index.or(existing_index) {
            Some(index) => index,
            None => self
                .items
                .last_key_value()
                .map_or(Some(0), |(index, _)| index.checked_add(1))
                .context("codex: malformed output item index overflow")?,
        };
        self.bind_identity(index, id)?;
        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
            anyhow::ensure!(
                self.items.iter().all(|(at, old)| *at == index
                    || old.get("call_id").and_then(Value::as_str) != Some(call_id)),
                "codex: conflicting duplicate function call identity"
            );
        }
        if let Some(old) = self.items.get(&index) {
            self.items.insert(index, merge_item(old, item)?);
        } else {
            self.items.insert(index, item.clone());
        }
        Ok(())
    }

    pub(super) fn resolved(&self, terminal: bool) -> Result<Vec<(u64, Value)>> {
        if terminal {
            anyhow::ensure!(
                self.parts.keys().all(|index| self
                    .items
                    .get(index)
                    .is_some_and(
                        |item| item.get("type").and_then(Value::as_str) == Some("message")
                    )),
                "codex: malformed completed content: no matching completed item"
            );
        }
        self.items
            .iter()
            .map(|(index, raw)| {
                let mut item = raw.clone();
                if item.get("type").and_then(Value::as_str) == Some("message") {
                    let content = item
                        .get_mut("content")
                        .and_then(Value::as_array_mut)
                        .context("codex: malformed message item: expected content array")?;
                    if let Some(parts) = self.parts.get(index) {
                        for (at, part) in parts {
                            let at =
                                usize::try_from(*at).context("codex: malformed content index")?;
                            if at > content.len() && !terminal {
                                // A lower content index may finish later. Only
                                // terminal reconciliation can prove it missing.
                                continue;
                            }
                            anyhow::ensure!(
                                at <= content.len(),
                                "codex: malformed completed content: missing earlier part"
                            );
                            if at == content.len() {
                                content.push(part.clone());
                            } else {
                                content[at] = merge_part(&content[at], part)?;
                            }
                        }
                    }
                }
                Ok((*index, item))
            })
            .collect()
    }

    /// Display only a completed snapshot's missing suffix. Complete snapshots
    /// must agree with already streamed text; they are not a second answer.
    pub(super) fn display(&mut self, resolved: &[(u64, Value)], tx: &EventTx) -> Result<bool> {
        let mut suffixes = Vec::new();
        for ((index, content), prefix) in &self.displayed {
            if prefix.is_empty() {
                continue;
            }
            let part = resolved
                .iter()
                .find(|(at, _)| at == index)
                .and_then(|(_, item)| item.get("content").and_then(Value::as_array))
                .and_then(|parts| usize::try_from(*content).ok().and_then(|at| parts.get(at)))
                .context(
                    "codex: malformed completed output: streamed content has no matching part",
                )?;
            anyhow::ensure!(
                part_text(part)?.is_some(),
                "codex: malformed completed output: streamed text has no matching text part"
            );
        }
        for (index, item) in resolved {
            if item.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            for (at, part) in item["content"].as_array().into_iter().flatten().enumerate() {
                let Some(text) = part_text(part)? else {
                    continue;
                };
                let prefix = self
                    .displayed
                    .get(&(*index, at as u64))
                    .map_or("", String::as_str);
                let suffix = text
                    .strip_prefix(prefix)
                    .context("codex: conflicting completed text and streamed prefix")?;
                if !suffix.is_empty() {
                    anyhow::ensure!(
                        !self.unkeyed_delivery
                            && self
                                .delivered_through
                                .is_none_or(|last| (*index, at as u64) >= last),
                        "codex: completed output requires inserting text before already displayed later output"
                    );
                    suffixes.push(suffix.to_string());
                }
            }
        }
        let mut displayed = false;
        for suffix in suffixes {
            displayed |= tx.send(Event::TextDelta(suffix)).is_ok();
        }
        Ok(displayed)
    }

    pub(super) fn shape(&self) -> String {
        let mut kinds = BTreeMap::new();
        let mut chars = 0;
        for item in self.items.values() {
            for part in item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                count_diagnostic_kind(
                    &mut kinds,
                    part.get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("<missing>"),
                );
            }
        }
        for part in self.parts.values().flat_map(BTreeMap::values) {
            chars += part_text(part)
                .ok()
                .flatten()
                .map_or(0, |text| text.chars().count());
        }
        format!(
            "completed content: {}; completed text: {chars} chars",
            diagnostic_counts(&kinds)
        )
    }
}

pub(super) fn part_text(part: &Value) -> Result<Option<&str>> {
    let kind = part
        .get("type")
        .and_then(Value::as_str)
        .context("codex: malformed completed content: missing string type")?;
    let field = match kind {
        "output_text" => "text",
        "refusal" => "refusal",
        _ => return Ok(None),
    };
    Ok(Some(part.get(field).and_then(Value::as_str).with_context(
        || {
            format!(
                "codex: malformed {} content: expected string {field}",
                part["type"]
            )
        },
    )?))
}

fn merge_part(old: &Value, new: &Value) -> Result<Value> {
    anyhow::ensure!(
        old.get("type") == new.get("type"),
        "codex: conflicting completed content types"
    );
    let (old_text, new_text) = (part_text(old)?, part_text(new)?);
    match (old_text, new_text) {
        (Some(old_text), Some(new_text)) => {
            anyhow::ensure!(
                old_text.is_empty() || new_text.is_empty() || old_text == new_text,
                "codex: conflicting completed content text"
            );
            if !old_text.is_empty() && new_text.is_empty() {
                return Ok(old.clone());
            }
            if old_text == new_text
                && old.as_object().map_or(0, |v| v.len()) > new.as_object().map_or(0, |v| v.len())
            {
                return Ok(old.clone());
            }
        }
        _ => anyhow::ensure!(old == new, "codex: conflicting completed content snapshots"),
    }
    Ok(new.clone())
}

fn merge_item(old: &Value, new: &Value) -> Result<Value> {
    for field in [
        "id",
        "type",
        "role",
        "phase",
        "call_id",
        "name",
        "arguments",
        "encrypted_content",
    ] {
        if let (Some(old), Some(new)) = (old.get(field), new.get(field)) {
            anyhow::ensure!(
                old == new,
                "codex: conflicting completed output item {field}"
            );
        }
    }
    let mut merged = new.clone();
    if new.get("type").and_then(Value::as_str) == Some("message") {
        let old_parts = old
            .get("content")
            .and_then(Value::as_array)
            .context("codex: malformed message item: expected content array")?;
        let new_parts = merged
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .context("codex: malformed message item: expected content array")?;
        for (at, old_part) in old_parts.iter().enumerate() {
            if let Some(new_part) = new_parts.get_mut(at) {
                *new_part = merge_part(old_part, new_part)?;
            } else {
                new_parts.push(old_part.clone());
            }
        }
    } else {
        anyhow::ensure!(old == new, "codex: conflicting completed output snapshots");
    }
    if let (Some(old), Some(new)) = (old.as_object(), merged.as_object_mut()) {
        for (key, value) in old {
            new.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    Ok(merged)
}
