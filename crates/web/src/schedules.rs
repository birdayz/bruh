//! Daemon-owned project schedules. Stored definitions are not live session grants.
mod db;
mod host;
mod worker;

pub(crate) use db::Database;
pub(crate) use host::with_schedules;
pub(crate) use worker::run;

use crate::{HttpResult, Server};
use anyhow::{Result, ensure};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use bruh_core::switching::session_handle;
use bruh_core::tool::{
    SCHEDULE_UPCOMING, ScheduleAction, ScheduleChange, ScheduleField, SchedulePrevious,
    ScheduleState, ScheduleTarget, ScheduleTiming as ScheduleCalendar,
};
use chrono::{DateTime, Utc};
use croner::parser::{CronParser, Seconds, Year};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::SystemTime};

const MAX_SCHEDULES: usize = 100;
const RUN_RETENTION: usize = 500;
const MAX_OFFSET: usize = 10_000;
const MAX_MESSAGE_BYTES: usize = 8192;
/// 9999-12-31T23:59:59.999Z, the latest time a protobuf Timestamp holds.
const LATEST: i64 = 253_402_300_799_999;

#[derive(Debug)]
struct Invalid(&'static str);
impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Invalid {}

fn now() -> i64 {
    DateTime::<Utc>::from(SystemTime::now()).timestamp_millis()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Timing {
    Once { at: String },
    Cron { cron: String, timezone: String },
}
impl Timing {
    fn next(&self, after: i64) -> Result<i64> {
        let next = match self {
            Self::Once { at } => DateTime::parse_from_rfc3339(at)
                .map_err(|_| Invalid("Use an RFC 3339 timestamp with an explicit offset"))?
                .timestamp_millis(),
            Self::Cron { cron, timezone } => {
                let timezone = timezone
                    .parse::<chrono_tz::Tz>()
                    .map_err(|_| Invalid("Use an IANA timezone such as Europe/Berlin"))?;
                ensure!(
                    cron.split_whitespace().count() == 5 && cron.len() <= 128,
                    Invalid("Use five cron fields: minute, hour, day of month, month, day of week")
                );
                let cron = CronParser::builder()
                    .seconds(Seconds::Disallowed)
                    .year(Year::Disallowed)
                    .build()
                    .parse(cron)
                    .map_err(|_| Invalid("Invalid cron expression"))?;
                let after =
                    DateTime::from_timestamp_millis(after).ok_or(Invalid("Invalid time"))?;
                cron.find_next_occurrence(&after.with_timezone(&timezone), false)
                    .map_err(|_| Invalid("Cron expression has no upcoming occurrence"))?
                    .timestamp_millis()
            }
        };
        ensure!(
            next > after,
            Invalid("The scheduled time must be in the future")
        );
        // What google.protobuf.Timestamp can carry (years 1 to 9999, UTC).
        ensure!(
            next <= LATEST,
            Invalid("The scheduled time must be before the year 10000 UTC")
        );
        Ok(next)
    }
}

/// Where each run is delivered. Required on create: an absent target used to
/// mean a fresh conversation, which callers took for "this one".
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Target {
    Named(NamedTarget),
    Session(SessionTarget),
}

#[derive(Debug, Deserialize)]
enum NamedTarget {
    /// The issuing conversation.
    #[serde(rename = "self")]
    This,
    /// A fresh conversation in the project on every run.
    #[serde(rename = "new")]
    New,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionTarget {
    session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Definition {
    name: String,
    timing: Timing,
    message: String,
    // Exact journal stem, never a path or a caller-supplied conversation ID.
    journal: Option<String>,
}
impl Definition {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 120
                && !self.name.chars().any(char::is_control),
            Invalid("Schedule name must be 1–120 bytes without control characters")
        );
        ensure!(
            !self.message.trim().is_empty() && self.message.len() <= MAX_MESSAGE_BYTES,
            Invalid("Message must be nonblank and at most 8192 UTF-8 bytes")
        );
        Ok(())
    }
}

#[derive(Clone)]
struct Job {
    id: String,
    project: String,
    definition: Definition,
    state: String,
    next_at: Option<i64>,
}
impl Job {
    fn view(&self, directory: &Path) -> Value {
        let session_id = self
            .definition
            .journal
            .as_ref()
            .map(|stem| bruh_core::switching::session_handle(&journal_path(directory, stem)));
        json!({"id":self.id,"name":self.definition.name,"timing":self.definition.timing,
            "target":{"sessionId":session_id},"state":self.state,"nextAt":self.next_at})
    }
    /// The view, its target also named by the web's conversation id (as the
    /// conversation list names it), for the web's panel and dashboard.
    fn web_view(&self, directory: &Path) -> Value {
        let mut view = self.view(directory);
        let id = self
            .definition
            .journal
            .as_deref()
            .map(|stem| stem.strip_prefix("web-").unwrap_or(stem));
        view["target"]["conversationId"] = json!(id);
        view
    }
    fn detail(&self, directory: &Path) -> Value {
        let mut detail = self.view(directory);
        detail["message"] = json!(self.definition.message);
        detail
    }
}

impl Definition {
    /// Where its runs go, as a call from the conversation at `source` sees it.
    fn target(&self, source: &Path) -> ScheduleTarget {
        match &self.journal {
            None => ScheduleTarget::New,
            Some(stem) if source.file_stem().and_then(|s| s.to_str()) == Some(stem) => {
                ScheduleTarget::This
            }
            Some(stem) => {
                let parent = source.parent().unwrap_or(Path::new(""));
                ScheduleTarget::Session(session_handle(&journal_path(parent, stem)))
            }
        }
    }

    fn calendar(&self) -> ScheduleCalendar {
        match &self.timing {
            Timing::Once { at } => ScheduleCalendar::At(at.clone()),
            Timing::Cron { cron, timezone } => ScheduleCalendar::Cron {
                cron: cron.clone(),
                timezone: timezone.clone(),
            },
        }
    }
}

impl Job {
    /// What holds for this schedule after `action`, as a call from the
    /// conversation at `source` made it. A deleted one has no runs.
    fn change(
        &self,
        action: ScheduleAction,
        changed: Vec<ScheduleField>,
        source: &Path,
        now: i64,
    ) -> ScheduleChange {
        let definition = &self.definition;
        let next_at = self.next_at.filter(|_| action != ScheduleAction::Deleted);
        let mut upcoming = Vec::new();
        // An overdue run is still owed, once; the ones after it count from now.
        if let (Timing::Cron { .. }, Some(next)) = (&definition.timing, next_at) {
            let mut at = next.max(now);
            while upcoming.len() < SCHEDULE_UPCOMING {
                let Ok(next) = definition.timing.next(at) else {
                    break;
                };
                upcoming.push(next);
                at = next;
            }
        }
        ScheduleChange {
            action,
            id: self.id.clone(),
            name: definition.name.clone(),
            timing: definition.calendar(),
            target: definition.target(source),
            message: definition.message.clone(),
            state: match self.state.as_str() {
                "paused" => ScheduleState::Paused,
                "finished" => ScheduleState::Finished,
                _ => ScheduleState::Active,
            },
            next_at,
            upcoming,
            changed,
            previous: None,
        }
    }

    /// This schedule after an update of `before`: paused, resumed or
    /// otherwise updated, which of its fields differ and what they were.
    fn updated_from(&self, before: &Job, source: &Path, now: i64) -> ScheduleChange {
        let (old, new) = (&before.definition, &self.definition);
        let changed: Vec<_> = [
            (old.name != new.name, ScheduleField::Name),
            (old.message != new.message, ScheduleField::Message),
            (old.timing != new.timing, ScheduleField::Timing),
            (old.journal != new.journal, ScheduleField::Target),
        ]
        .into_iter()
        .filter_map(|(differs, field)| differs.then_some(field))
        .collect();
        let action = match (before.state.as_str(), self.state.as_str()) {
            (from, "paused") if from != "paused" => ScheduleAction::Paused,
            ("paused" | "finished", "active") => ScheduleAction::Resumed,
            _ => ScheduleAction::Updated,
        };
        let previous = (!changed.is_empty()).then(|| {
            Box::new(SchedulePrevious {
                name: old.name.clone(),
                timing: old.calendar(),
                target: old.target(source),
                message: old.message.clone(),
            })
        });
        ScheduleChange {
            previous,
            ..self.change(action, changed, source, now)
        }
    }
}

fn journal_path(directory: &Path, stem: &str) -> std::path::PathBuf {
    directory.join(format!("{stem}.jsonl"))
}

#[derive(Clone, Copy, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Page {
    offset: usize,
    limit: usize,
}
impl Default for Page {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 20,
        }
    }
}
impl Page {
    fn validate(self) -> Result<Self> {
        ensure!(
            self.offset <= MAX_OFFSET && (1..=50).contains(&self.limit),
            Invalid("Invalid page offset or limit")
        );
        Ok(self)
    }
    fn result<T: Serialize>(self, key: &str, mut rows: Vec<T>) -> Value {
        let next_offset = self.offset + self.limit;
        let next = (rows.len() > self.limit && next_offset <= MAX_OFFSET).then_some(next_offset);
        rows.truncate(self.limit);
        json!({ (key): rows, "nextOffset": next })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadQuery {
    project: Option<String>,
    id: Option<String>,
    #[serde(default)]
    errors_only: bool,
    offset: Option<usize>,
    limit: Option<usize>,
}

impl ReadQuery {
    fn page(&self) -> Result<Page> {
        Page {
            offset: self.offset.unwrap_or_default(),
            limit: self.limit.unwrap_or(Page::default().limit),
        }
        .validate()
    }
}

fn read_error(error: anyhow::Error) -> (StatusCode, String) {
    if let Some(invalid) = error.downcast_ref::<Invalid>() {
        return crate::bad(invalid);
    }
    eprintln!("project schedule read failed: {error:#}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Schedule data is unavailable".into(),
    )
}

pub(crate) async fn list(
    State(server): State<Arc<Server>>,
    Query(query): Query<ReadQuery>,
) -> HttpResult<Json<Value>> {
    let page = query.page().map_err(read_error)?;
    let project = query
        .project
        .ok_or_else(|| crate::bad("Project is required"))?;
    let directory = server.options.directory.clone();
    server
        .schedules
        .access(move |db| db.list(&project, &directory, page, Job::web_view))
        .await
        .map(Json)
        .map_err(read_error)
}

pub(crate) async fn history(
    State(server): State<Arc<Server>>,
    Query(query): Query<ReadQuery>,
) -> HttpResult<Json<Value>> {
    let page = query.page().map_err(read_error)?;
    server
        .schedules
        .access(move |db| {
            db.history(
                query.project.as_deref(),
                query.id.as_deref(),
                query.errors_only,
                page,
            )
        })
        .await
        .map(Json)
        .map_err(read_error)
}

#[cfg(test)]
mod tests;
