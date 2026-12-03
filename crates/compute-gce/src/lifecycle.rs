//! Power lifecycle with a compare-and-swap revision held in instance labels.
use crate::{
    Gce,
    api::{Method, filter, last_segment, operation_error, status_of},
    provider::{OPERATION, REVISION},
};
use anyhow::{Context, Result, bail, ensure};
use bruh_compute::{MutationContext, Operation};
use serde_json::{Value, json};

const ACTION: &str = "bruh-action";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Pause,
    Start,
    Stop,
}

/// Operation IDs double as GCE `requestId`s and label values.
fn operation_uuid(id: &str) -> Result<String> {
    let parsed = uuid::Uuid::parse_str(id)
        .ok()
        .filter(|u| !u.is_nil() && u.hyphenated().to_string() == id);
    ensure!(
        parsed.is_some(),
        "operation ID must be a lowercase hyphenated UUID"
    );
    Ok(id.into())
}

fn revision_of(labels: &Value) -> Result<u64> {
    match labels[REVISION].as_str() {
        None => Ok(0),
        Some(value) => value.parse().context("invalid bruh-revision label"),
    }
}

fn operation(id: &str, op: &Value, result: Option<Value>) -> Operation {
    let (state, error) = match op["status"].as_str() {
        Some("DONE") => match operation_error(op) {
            Some(error) => ("failed", Some(error)),
            None => ("completed", None),
        },
        Some("RUNNING") => ("pending", None),
        _ => ("accepted", None),
    };
    Operation {
        id: id.into(),
        state: state.into(),
        result,
        error,
    }
}

impl Gce {
    pub(crate) async fn mutate(
        &self,
        action: Action,
        request: &str,
        context: &MutationContext,
    ) -> Result<Operation> {
        let op_id = operation_uuid(&context.operation_id)?;
        let deadline = self.deadline();
        let path = self.zone_path(&format!("instances/{}", self.instance_name(request)?));
        let raw = self
            .raw_instance(request)
            .await?
            .context("sandbox is missing; lifecycle operations never provision")?;
        let labels = &raw["labels"];
        let revision = revision_of(labels)?;
        let (revision, verb) = if labels[OPERATION].as_str() == Some(&op_id) {
            if let Some(expected) = context.expected_revision {
                ensure!(
                    revision == expected + 1,
                    "operation {op_id} was applied at revision {revision}, not {}",
                    expected + 1
                );
            }
            (
                revision,
                labels[ACTION].as_str().unwrap_or_default().to_string(),
            )
        } else {
            if let Some(expected) = context.expected_revision {
                ensure!(
                    revision == expected,
                    "revision conflict: expected {expected}, sandbox is at revision {revision}"
                );
            }
            let verb = match action {
                Action::Pause => "suspend",
                Action::Stop => "stop",
                Action::Start
                    if matches!(raw["status"].as_str(), Some("SUSPENDED" | "SUSPENDING")) =>
                {
                    "resume"
                }
                Action::Start => "start",
            };
            let mut next = labels.clone();
            next[REVISION] = (revision + 1).to_string().into();
            next[OPERATION] = op_id.clone().into();
            next[ACTION] = verb.into();
            let body = json!({"labels": next, "labelFingerprint": raw["labelFingerprint"]});
            match self
                .operate(
                    Method::Post,
                    &format!("{path}/setLabels"),
                    &self.request_uuid(&[&op_id, "labels"]),
                    Some(body),
                    deadline,
                )
                .await
            {
                Err(error) if status_of(&error) == Some(412) => {
                    bail!(
                        "concurrent lifecycle mutation (label fingerprint changed); inspect and retry"
                    )
                }
                other => other?,
            };
            (revision + 1, verb.to_string())
        };
        ensure!(
            matches!(verb.as_str(), "suspend" | "stop" | "resume" | "start"),
            "operation {op_id} recorded an unknown action"
        );
        let expected_verb = match action {
            Action::Pause => verb == "suspend",
            Action::Stop => verb == "stop",
            Action::Start => verb == "resume" || verb == "start",
        };
        ensure!(
            expected_verb,
            "operation {op_id} was recorded for another action ({verb})"
        );
        let op = match self
            .submit(Method::Post, &format!("{path}/{verb}"), &op_id, None)
            .await
        {
            Ok(op) => self.settle(op, deadline).await?,
            Err(error) if status_of(&error).is_some() => {
                return Ok(Operation {
                    id: op_id,
                    state: "failed".into(),
                    result: Some(json!({"revision": revision})),
                    error: Some(format!("{error:#}")),
                });
            }
            Err(error) => {
                return Err(error
                    .context("lifecycle outcome is uncertain; retry with the same operation ID"));
            }
        };
        let status = self
            .get(&path)
            .await?
            .and_then(|raw| raw["status"].as_str().map(str::to_lowercase));
        Ok(operation(
            &op_id,
            &op,
            Some(json!({"revision": revision, "action": verb, "status": status})),
        ))
    }

    pub(crate) async fn lookup_operation(&self, id: &str) -> Result<Option<Operation>> {
        let id = operation_uuid(id)?;
        let ops = self
            .list_all(
                &self.zone_path("operations"),
                &filter(&[("clientOperationId", &id)]),
            )
            .await?;
        Ok(ops
            .into_iter()
            .find(|op| op["clientOperationId"] == id.as_str())
            .map(|op| {
                let result = json!({
                    "type": op["operationType"],
                    "target": op["targetLink"].as_str().map(last_segment),
                    "progress": op["progress"],
                });
                operation(&id, &op, Some(result))
            }))
    }

    pub(crate) async fn lifecycle_state(&self, request: &str) -> Result<Option<Value>> {
        let Some(raw) = self.raw_instance(request).await? else {
            return Ok(None);
        };
        let status = raw["status"].as_str().unwrap_or("unknown");
        let scheduling = &raw["scheduling"];
        let spot = scheduling["provisioningModel"] == "SPOT";
        let preempted = if spot && matches!(status, "TERMINATED" | "STOPPED") {
            let id = raw["id"].as_str().unwrap_or_default();
            let ops = self
                .list_all(
                    &self.zone_path("operations"),
                    &filter(&[
                        ("targetId", id),
                        ("operationType", "compute.instances.preempted"),
                    ]),
                )
                .await?;
            Some(!ops.is_empty())
        } else {
            None
        };
        Ok(Some(json!({
            "revision": revision_of(&raw["labels"])?,
            "status": status.to_lowercase(),
            "operation_id": raw["labels"][OPERATION],
            "spot": spot,
            "termination_action": scheduling["instanceTerminationAction"].as_str().map(str::to_lowercase),
            "termination_timestamp": raw["resourceStatus"]["scheduling"]["terminationTimestamp"],
            "preempted": preempted,
            "last_start": raw["lastStartTimestamp"],
            "last_stop": raw["lastStopTimestamp"],
            "last_suspended": raw["lastSuspendedTimestamp"],
        })))
    }
}
