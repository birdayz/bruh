//! RFC 0011 experiment. Nothing in the application depends on this crate.
//! All three adapters share the same query/replay contract and core data types.

pub mod files;
pub mod fixture;
pub mod legacy_session;
pub mod sqlite;

use crate::legacy_session::{AuxiliaryCall, Loaded, Meta};
use anyhow::{Result, ensure};
use bruh_core::item::{Cost, Item, Opaque};
use serde::{Deserialize, Serialize};

pub use bruh_core::item::Usage;
pub use files::Jsonl;
pub use sqlite::{Mode, Sqlite};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub id: i64,
    pub name: Option<String>,
    pub project: String,
    pub provider: String,
    pub model: String,
    pub created: i64,
    pub activity: i64,
    pub revision: i64,
}

impl Info {
    pub fn meta(&self) -> Meta {
        Meta {
            version: 1,
            provider: self.provider.clone(),
            model: self.model.clone(),
            cwd: self.project.clone(),
        }
    }

    pub fn key(&self) -> Key {
        Key {
            activity: self.activity,
            id: self.id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub activity: i64,
    pub id: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Query<'a> {
    pub project: Option<&'a str>,
    pub after: Option<Key>,
    pub limit: usize,
}

impl Query<'_> {
    pub fn accepts(&self, info: &Info) -> bool {
        self.project.is_none_or(|p| p == info.project)
            && self.after.is_none_or(|key| info.key() < key)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Item(Item),
    Usage(Usage),
    Auxiliary(AuxiliaryCall),
    Compacted { items: Vec<Item> },
}

impl Record {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Item(_) => "item",
            Self::Usage(_) => "usage",
            Self::Auxiliary(_) => "auxiliary",
            Self::Compacted { .. } => "compacted",
        }
    }

    /// The indexed scope is original user/assistant text, not tool payloads,
    /// opaque state, or synthetic compaction summaries.
    pub fn search_text(&self) -> Option<&str> {
        match self {
            Self::Item(Item::Message { text, .. }) => Some(text),
            _ => None,
        }
    }
}

/// Includes the existing loader's provenance repair for old reasoning records.
pub fn decode(bytes: &[u8], meta: &Meta) -> Result<Record> {
    let mut record: Record = serde_json::from_slice(bytes)?;
    if let Record::Item(Item::Reasoning { opaque, .. }) = &mut record
        && opaque.is_none()
    {
        #[derive(Deserialize)]
        struct Legacy {
            raw: Option<serde_json::Value>,
        }
        let legacy: Legacy = serde_json::from_slice(bytes)?;
        if let Some(raw) = legacy.raw.filter(|v| !v.is_null()) {
            *opaque = Some(Opaque::new(&meta.provider, &meta.model, raw));
        }
    }
    Ok(record)
}

#[derive(Debug, Serialize)]
pub struct Replay {
    pub meta: Meta,
    pub items: Vec<Item>,
    pub cost: Cost,
}

pub fn replay_loaded(loaded: Loaded) -> Result<Replay> {
    let mut cost = Cost::default();
    for usage in loaded.usage {
        cost.record(usage);
    }
    Ok(Replay {
        meta: loaded
            .meta
            .ok_or_else(|| anyhow::anyhow!("missing session header"))?,
        items: loaded.items,
        cost,
    })
}

/// Deliberately small prototype seam, not the final production API. In
/// particular this has no leases, rich search grammar, or durable cursor codec.
pub trait SessionStore {
    fn label(&self) -> &'static str;
    fn list(&self, query: &Query<'_>) -> Result<Vec<Info>>;
    fn search(&self, word: &str, query: &Query<'_>) -> Result<Vec<Info>>;
    fn load(&self, id: i64) -> Result<Loaded>;
    fn replay(&self, id: i64) -> Result<Replay>;
    fn rename(&mut self, id: i64, revision: i64, name: Option<&str>) -> Result<()>;
    fn append(&mut self, id: i64, head: i64, records: &[Record], activity: i64) -> Result<i64>;
}

pub fn validate_word(word: &str) -> Result<()> {
    ensure!(
        !word.is_empty() && word.bytes().all(|c| c.is_ascii_alphanumeric()),
        "prototype search accepts one ASCII alphanumeric word, not FTS/regex syntax"
    );
    Ok(())
}

pub fn contains_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|token| token.eq_ignore_ascii_case(word))
}

pub fn page(mut rows: Vec<Info>, query: &Query<'_>) -> Vec<Info> {
    rows.retain(|row| query.accepts(row));
    rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.key()));
    rows.truncate(query.limit);
    rows
}

pub fn assert_loaded_equal(a: &Loaded, b: &Loaded) {
    assert_eq!(
        serde_json::to_value(&a.meta).unwrap(),
        serde_json::to_value(&b.meta).unwrap()
    );
    assert_eq!(a.items, b.items);
    assert_eq!(a.usage, b.usage);
    assert_eq!(
        serde_json::to_value(&a.auxiliary).unwrap(),
        serde_json::to_value(&b.auxiliary).unwrap()
    );
}
