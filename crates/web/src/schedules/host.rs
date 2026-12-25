use super::*;
use crate::schedules::db::Patch;
use async_trait::async_trait;
use bruh_core::{
    Inbox,
    execution::{Host, HostEffect, Operation, validation},
    messaging::Sender,
    session_store::{SessionQuery, SessionStore},
    switching::session_handle,
    tool::{ScheduleAction, ScheduleChange},
};
use serde::de::DeserializeOwned;
use std::path::PathBuf;

pub(crate) fn with_schedules(
    server: &Arc<Server>,
    host: Arc<dyn Host>,
    inbox: Inbox,
    project: String,
) -> Arc<dyn Host> {
    Arc::new(Scoped {
        host,
        grant: Grant {
            sender: inbox.sender("root"),
            database: server.schedules.clone(),
            directory: server.options.directory.clone(),
            store: server.store.clone(),
            stop: server.shutdown.clone(),
            project,
        },
    })
}

struct Scoped {
    host: Arc<dyn Host>,
    grant: Grant,
}

#[async_trait]
impl Host for Scoped {
    fn snapshot(&self) -> Option<Arc<dyn Host>> {
        Some(Arc::new(Self {
            host: self.host.snapshot().unwrap_or_else(|| self.host.clone()),
            grant: self.grant.clone(),
        }))
    }

    fn operations(&self) -> Vec<Operation> {
        let mut operations = self.host.operations();
        if !self.grant.stop.is_cancelled() && self.grant.sender.source().is_ok() {
            operations.extend(operations_for_schedules());
        }
        operations
    }

    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_with_effects(name, args).await.0
    }

    async fn call_with_effects(
        &self,
        name: &str,
        args: Value,
    ) -> (Result<Value, String>, Vec<HostEffect>) {
        if name.starts_with("schedule.") {
            match self.grant.call(name, args).await {
                Ok((value, change)) => (
                    Ok(value),
                    change.map(HostEffect::Schedule).into_iter().collect(),
                ),
                Err(error) => (Err(error), Vec::new()),
            }
        } else {
            self.host.call_with_effects(name, args).await
        }
    }
}

#[derive(Clone)]
struct Grant {
    sender: Sender,
    database: Database,
    directory: PathBuf,
    store: Arc<dyn SessionStore>,
    stop: tokio_util::sync::CancellationToken,
    project: String,
}

fn field<T: DeserializeOwned>(args: &Value, name: &str) -> Result<Option<T>> {
    args.get(name)
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(Into::into)
}

impl Grant {
    fn source_path(&self) -> Result<PathBuf> {
        ensure!(
            !self.stop.is_cancelled(),
            Invalid("Scheduler is shutting down")
        );
        self.sender
            .source()
            .map_err(|_| Invalid("Session changed"))?
            .identity
            .session
            .ok_or_else(|| Invalid("Session has no journal").into())
    }

    fn resolve_target(&self, source: &Path, target: Target) -> Result<Option<String>> {
        let id = match target {
            Target::Named(NamedTarget::New) => return Ok(None),
            Target::Named(NamedTarget::This) => "self".to_owned(),
            Target::Session(SessionTarget { session_id }) => session_id,
        };
        let found = if id == "self" || id == session_handle(source) {
            source.to_owned()
        } else {
            let missing =
                || Invalid("Target session not found in this project; use sessions.search");
            ensure!(id.len() == 13 && id.starts_with('s'), missing());
            let mut cursor = None;
            loop {
                let page = self.store.list(&SessionQuery {
                    project: Some(self.project.clone()),
                    after: cursor,
                    limit: 200,
                })?;
                if let Some(info) = page
                    .sessions
                    .into_iter()
                    .find(|info| session_handle(&info.path) == id)
                {
                    break info.path;
                }
                cursor = Some(page.next.ok_or_else(missing)?);
            }
        };
        let invalid =
            || Invalid("Target must be a regular journal in the daemon's session directory");
        let stem = found
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        ensure!(
            found.extension().is_some_and(|ext| ext == "jsonl")
                && crate::valid_id(stem).is_ok()
                && found.parent().and_then(|p| p.canonicalize().ok())
                    == Some(self.directory.canonicalize()?),
            invalid()
        );
        match std::fs::symlink_metadata(&found) {
            Ok(metadata) => ensure!(metadata.is_file(), invalid()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && found == source => {}
            Err(_) => return Err(invalid().into()),
        }
        Ok(Some(stem.into()))
    }

    /// The operation's value, and for one that changed a schedule, what
    /// holds afterwards.
    async fn call(
        &self,
        name: &str,
        args: Value,
    ) -> Result<(Value, Option<ScheduleChange>), String> {
        let op = operations_for_schedules()
            .into_iter()
            .find(|op| op.name == name)
            .ok_or("Unknown schedule operation")?;
        validation::validate(&op.input_schema, &args)?;
        let name = name.to_owned();
        let grant = self.clone();
        self.source_path().map_err(model_error)?;
        self.database
            .access(move |db| {
                let source = grant.source_path()?;
                let project = &grant.project;
                let directory = &grant.directory;
                let id = args["id"].as_str().unwrap_or_default();
                let target = || {
                    field::<Target>(&args, "target")?
                        .map(|target| grant.resolve_target(&source, target))
                        .transpose()
                };
                // Recheck after resolving the target. An admitted write may finish
                // after revocation; never hold an inbox lock across storage I/O.
                let admit = || grant.source_path().map(|_| ());
                match name.as_str() {
                    "schedule.create" => {
                        let definition = Definition {
                            name: args["name"].as_str().expect("validated").to_owned(),
                            message: args["message"].as_str().expect("validated").to_owned(),
                            timing: serde_json::from_value(args["timing"].clone())?,
                            journal: target()?.flatten(),
                        };
                        admit()?;
                        let at = now();
                        let job = db.create(project.clone(), definition, at)?;
                        let change = job.change(ScheduleAction::Created, Vec::new(), &source, at);
                        Ok((job.view(directory), Some(change)))
                    }
                    "schedule.update" => {
                        let patch = Patch {
                            name: field(&args, "name")?,
                            message: field(&args, "message")?,
                            timing: field(&args, "timing")?,
                            journal: target()?,
                            enabled: field(&args, "enabled")?,
                        };
                        admit()?;
                        let at = now();
                        let (before, after) = db.update(project, id, patch, at)?;
                        let change = after.updated_from(&before, &source, at);
                        Ok((after.view(directory), Some(change)))
                    }
                    "schedule.delete" => {
                        admit()?;
                        let before = db.delete(project, id)?;
                        let change =
                            before.change(ScheduleAction::Deleted, Vec::new(), &source, now());
                        Ok((json!({"deleted":true}), Some(change)))
                    }
                    "schedule.get" => Ok((db.get(project, id)?.detail(directory), None)),
                    "schedule.list" => Ok((
                        db.list(
                            project,
                            directory,
                            serde_json::from_value::<Page>(args)?.validate()?,
                            Job::view,
                        )?,
                        None,
                    )),
                    "schedule.runs" => Ok((
                        db.history(
                            Some(project),
                            args["id"].as_str(),
                            args["errorsOnly"].as_bool().unwrap_or(false),
                            serde_json::from_value::<Page>(args.clone())?.validate()?,
                        )?,
                        None,
                    )),
                    _ => unreachable!("operation was validated"),
                }
            })
            .await
            .map_err(model_error)
    }
}

fn model_error(error: anyhow::Error) -> String {
    if let Some(invalid) = error.downcast_ref::<Invalid>() {
        return invalid.to_string();
    }
    eprintln!("project schedule operation failed: {error:#}");
    "Schedule operation failed; check daemon logs".into()
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn operations_for_schedules() -> Vec<Operation> {
    let string = json!({"type":"string"});
    let id = json!({"type":"string","minLength":1,"maxLength":128});
    let message = json!({"type":"string","minLength":1,"maxLength":MAX_MESSAGE_BYTES});
    let nullable_text = json!({"type":["string","null"]});
    let nullable_number = json!({"type":["integer","null"]});
    let timing = json!({"oneOf":[
        object(json!({"at":{"type":"string","minLength":1,"maxLength":64}}), &["at"]),
        object(json!({"cron":{"type":"string","minLength":1,"maxLength":128},"timezone":{"type":"string","minLength":1,"maxLength":128}}), &["cron","timezone"]),
    ]});
    let target = json!({"oneOf":[
        {"enum":["self","new"]},
        object(json!({"sessionId":id}), &["sessionId"]),
    ]});
    let summary = object(
        json!({"id":id,"name":string,"timing":timing,
        "target":object(json!({"sessionId":nullable_text}), &["sessionId"]),
        "state":{"enum":["active","paused","finished"]},"nextAt":nullable_number}),
        &["id", "name", "timing", "target", "state", "nextAt"],
    );
    let mut detail = summary.clone();
    detail["properties"]["message"] = message.clone();
    detail["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("message"));
    let run = object(
        json!({"id":id,"scheduleId":id,"name":string,"scheduledAt":{"type":"integer"},
        "startedAt":{"type":"integer"},"finishedAt":nullable_number,"status":{"enum":["running","completed","failed","stopped","discarded","interrupted"]},
        "conversationId":nullable_text,"error":nullable_text}),
        &[
            "id",
            "scheduleId",
            "name",
            "scheduledAt",
            "startedAt",
            "finishedAt",
            "status",
            "conversationId",
            "error",
        ],
    );
    let page = |key: &str, schema: Value| {
        object(
            json!({(key):{"type":"array","items":schema},"nextOffset":nullable_number}),
            &[key, "nextOffset"],
        )
    };
    let offset = json!({"type":"integer","minimum":0,"maximum":MAX_OFFSET});
    let limit = json!({"type":"integer","minimum":1,"maximum":50});
    let name = json!({"type":"string","minLength":1,"maxLength":120});
    let op = |name: &str, description: &str, input_schema, output_schema| Operation {
        name: name.into(),
        description: description.into(),
        input_schema,
        output_schema: Some(output_schema),
        mcp: None,
    };
    vec![
        op(
            "schedule.create",
            "Schedule a message to this conversation (target 'self'), a fresh conversation per run ('new'), or another conversation in this project ({sessionId}). Set timing.at to a future RFC 3339 timestamp with offset, or timing.cron to five cron fields and timing.timezone to an IANA zone. A reminder or follow-up for yourself wants 'self'; take another session's id from sessions.search.",
            object(
                json!({"name":name,"message":message,"timing":timing,"target":target}),
                &["name", "message", "timing", "target"],
            ),
            summary.clone(),
        ),
        op(
            "schedule.get",
            "Read a schedule in this project, including its message.",
            object(json!({"id":id}), &["id"]),
            detail,
        ),
        op(
            "schedule.list",
            "List schedules in this project, without their messages. Times are Unix milliseconds.",
            object(json!({"offset":offset,"limit":limit}), &[]),
            page("schedules", summary.clone()),
        ),
        op(
            "schedule.update",
            "Edit a schedule in this project. Set enabled false to pause, true to resume. Set target to 'self', 'new' (a fresh conversation per run) or {sessionId}. These changes do not affect a claimed run. To re-arm a finished one-off, set a new time.",
            object(
                json!({"id":id,"name":name,"message":message,"timing":timing,"target":target,"enabled":{"type":"boolean"}}),
                &["id"],
            ),
            summary,
        ),
        op(
            "schedule.delete",
            "Delete a schedule in this project. This stops future runs but does not stop a claimed run or erase its execution history.",
            object(json!({"id":id}), &["id"]),
            object(json!({"deleted":{"const":true}}), &["deleted"]),
        ),
        op(
            "schedule.runs",
            "List this project's recent executions newest first. Filter by schedule id (including deleted schedules) or errorsOnly. Success means the consuming root turn completed, not that every tool call succeeded. Times are Unix milliseconds.",
            object(
                json!({"id":id,"errorsOnly":{"type":"boolean"},"offset":offset,"limit":limit}),
                &[],
            ),
            page("runs", run),
        ),
    ]
}
