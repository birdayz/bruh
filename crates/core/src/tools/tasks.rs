//! The model's verb for work the runtime is still finishing.
//!
//! Deferring is useless without a way back to the result, and a model has no
//! sleep primitive — so `collect` observes by default. A caller can limit its
//! observation without cancelling the work. Queued input does not end the wait.
//!
//! A quick check of running work (`now`, a short `wait_ms`, `status`) gains
//! nothing from an immediate "not yet" but costs the model a step. While
//! `tools.tasks.poll_wait` is set, such a check is held until there is
//! something to say: the task or another one ends, input arrives, or the wait
//! elapses ([`crate::task::Tasks::hold_poll`]).

use async_trait::async_trait;
use serde::Deserialize;
use std::time::Duration;

use crate::task::{PollKind, Tasks};
use crate::tool::{Async, BuiltinSettings, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};

#[derive(Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    id: Option<serde_json::Value>,
    /// Return whatever the state is instead of waiting for it.
    #[serde(default)]
    now: bool,
    wait_ms: Option<u64>,
}

pub struct TasksTool(pub Tasks);

impl TasksTool {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "tasks".into(),
            description: description(self.0.poll_wait()),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "status", "collect", "cancel"],
                        "description": "What to do."
                    },
                    "id": {
                        "type": "string",
                        "description": "The owner-qualified future_id string, for status, collect and cancel. Legacy numeric IDs are not accepted."
                    },
                    "now": {
                        "type": "boolean",
                        "description":
                            "For collect: check immediately, taking precedence over wait_ms."
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "For collect: observe for at most this many milliseconds. \
                            If not ready, returns {id, state, ready: false} without stopping work."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            // It reads a table. Deferring it would be absurd.
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        }
    }
}

/// The tool's description as `poll_wait` makes it.
fn description(poll_wait: Option<Duration>) -> String {
    let mut text = String::from(
        "Inspect and collect work started in the background. \
         `list` shows what is open; `status` inspects one task without consuming its result; \
         `collect` returns a task's result, \
         including its duration. It waits until ready by default. `wait_ms` limits only \
         the wait, not the work; `now: true` checks immediately. A pending result keeps \
         the original ID. `cancel` stops the named work.",
    );
    if let Some(wait) = poll_wait {
        text.push_str(&format!(
            " A check of running work (`status`, `now`, or a shorter `wait_ms`) is held \
             until that task or another one ends, input arrives, or up to {}; inside a script \
             only while the script has done nothing else. Completion notices include results.",
            spoken_wait(wait)
        ));
    }
    text
}

/// A wait as a description says it: "2 minutes", "90 seconds".
pub fn spoken_wait(wait: Duration) -> String {
    match wait.as_secs() {
        60 => "1 minute".into(),
        secs if secs > 60 && secs % 60 == 0 => format!("{} minutes", secs / 60),
        1 => "1 second".into(),
        secs if secs > 0 => format!("{secs} seconds"),
        _ => format!("{} ms", wait.as_millis()),
    }
}

#[async_trait]
impl Tool for TasksTool {
    /// `tools.tasks.poll_wait` is this table's policy: set it, and say so in
    /// the description.
    fn configure(
        &self,
        settings: &BuiltinSettings,
        def: &ToolDef,
    ) -> Option<(std::sync::Arc<dyn Tool>, ToolDef)> {
        let current = self.0.poll_wait();
        if settings.poll_wait == current {
            return None;
        }
        self.0.set_poll_wait(settings.poll_wait);
        let mut def = def.clone();
        let old = description(current);
        let new = description(settings.poll_wait);
        def.description = match def.description.strip_prefix(&old) {
            Some(rest) => format!("{new}{rest}"),
            None => new,
        };
        Some((std::sync::Arc::new(TasksTool(self.0.clone())), def))
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        // Collection preserves whichever typed result the original tool produced.
        Some(serde_json::json!(true))
    }

    async fn run(&self, args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };

        match args.action.as_str() {
            "list" => {
                let (all, entries) = (self.0.list(), self.0.entries());
                let text = if all.is_empty() {
                    "no background tasks".into()
                } else {
                    all.join("\n")
                };
                ToolOut::Done(Done::ok(text).with_value(serde_json::Value::Array(entries)))
            }

            "status" => {
                let Some(handle) = args.id else {
                    return ToolOut::err("status needs an id");
                };
                let id = match parse_id(&self.0, &handle) {
                    Ok(id) => id,
                    Err(error) => return ToolOut::err(error),
                };
                if let Some(hold) = self.0.poll_wait()
                    && self.0.is_pending(id)
                {
                    return ToolOut::poll(self.0.clone(), id, PollKind::Status, None, hold);
                }
                match self.0.inspect(id) {
                    Some(entry) => ToolOut::Done(Done::json(entry)),
                    None => ToolOut::err(format!("no task {}", self.0.public_id(id))),
                }
            }

            "collect" => {
                let Some(handle) = args.id else {
                    return ToolOut::err("collect needs an id");
                };
                let id = match parse_id(&self.0, &handle) {
                    Ok(id) => id,
                    Err(error) => return ToolOut::err(error),
                };
                let limit = (!args.now)
                    .then_some(args.wait_ms.map(Duration::from_millis))
                    .flatten();
                let checks = args.now || args.wait_ms.is_some();
                if let Some(hold) = self.0.poll_wait()
                    && checks
                    && limit.is_none_or(|limit| limit < hold)
                    && self.0.is_pending(id)
                {
                    let limit = limit.filter(|limit| !limit.is_zero());
                    let ToolOut::Deferred(work) =
                        ToolOut::poll(self.0.clone(), id, PollKind::Collect, limit, hold)
                    else {
                        unreachable!()
                    };
                    return ToolOut::Deferred(work.map(|done| async { collected(done) }));
                }
                if args.now || args.wait_ms == Some(0) {
                    return ToolOut::Done(collected(self.0.collect_now(id)));
                }
                let ToolOut::Deferred(work) = ToolOut::collect(self.0.clone(), id, limit) else {
                    unreachable!()
                };
                ToolOut::Deferred(work.map(|done| async { collected(done) }))
            }

            "cancel" => {
                let Some(handle) = args.id else {
                    return ToolOut::err("cancel needs an id");
                };
                let id = match parse_id(&self.0, &handle) {
                    Ok(id) => id,
                    Err(error) => return ToolOut::err(error),
                };
                let public_id = self.0.public_id(id);
                if self.0.cancel(id) {
                    ToolOut::Done(Done::ok(format!("task {public_id} cancelled")).with_value(
                        serde_json::json!({
                            "id": public_id,
                            "cancelled": true,
                            "state": "cancelled",
                        }),
                    ))
                } else {
                    ToolOut::err(format!("task {public_id} is not running"))
                }
            }

            other => ToolOut::err(format!(
                "unknown action `{other}` (list, status, collect, cancel)"
            )),
        }
    }
}

fn parse_id(tasks: &Tasks, value: &serde_json::Value) -> Result<u64, String> {
    match value {
        serde_json::Value::String(handle) => tasks.parse_public_id(handle),
        serde_json::Value::Number(_) => Err("task id must be an owner-qualified future_id string; legacy numeric IDs cannot identify their owner".into()),
        _ => Err("task id must be an owner-qualified future_id string".into()),
    }
}

/// Keep the tool's payload and typed attachments, but make runtime metadata
/// visible to the model too: provider encoders deliberately omit elapsed time.
fn collected(mut done: Done) -> Done {
    if let Some(elapsed) = done
        .elapsed
        .filter(|_| done.output_kind == crate::tool::OutputKind::Text)
    {
        if !done.is_error && done.value.is_none() {
            done.value = done.code_value(false).ok().map(Box::new);
        }
        done.text.push_str(&format!(
            "\n\nTask duration: {}",
            crate::fmt::tool_duration(elapsed)
        ));
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::State;
    use crate::tool::Done;
    use serde_json::json;
    use std::path::PathBuf;

    fn ctx() -> ToolCtx {
        ToolCtx {
            cwd: PathBuf::from("."),
        }
    }

    async fn call(t: &TasksTool, args: serde_json::Value) -> Done {
        match t.run(args, &ctx()).await {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(work) => work.await,
        }
    }

    #[tokio::test]
    async fn list_says_so_when_there_is_nothing() {
        let t = TasksTool(Tasks::new());
        let out = call(&t, json!({ "action": "list" })).await;
        assert!(!out.is_error);
        assert!(out.text.contains("no background tasks"), "{}", out.text);
    }

    #[tokio::test]
    async fn collect_returns_the_result() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "{}", async { Done::ok("built") });
        let t = TasksTool(tasks.clone());

        let out = call(
            &t,
            json!({ "action": "collect", "id": tasks.public_id(id) }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.text,
            format!(
                "built\n\nTask duration: {}",
                crate::fmt::tool_duration(out.elapsed.unwrap())
            )
        );
    }

    #[tokio::test]
    async fn collect_preserves_raw_body_kind_and_metadata_without_duration_footer() {
        let tasks = Tasks::new();
        let content = "\u{feff}first\r\nlast";
        let mut original = Done::raw_text(
            content,
            crate::tool::ReadMetadata {
                path: "/work/a.txt".into(),
                file_bytes: content.len(),
                total_lines: 2,
                start_line: 1,
                start_byte: 0,
                end_byte: content.len(),
                selected_end_byte: content.len(),
                truncated: false,
            },
        );
        original.metadata.computer = Some("devbox".into());
        let expected = original.clone();
        let id = tasks.spawn("read", "{}", async move { original });
        let out = call(
            &TasksTool(tasks.clone()),
            json!({"action": "collect", "id": tasks.public_id(id)}),
        )
        .await;
        assert_eq!(out.text, content);
        assert_eq!(out.output_kind, expected.output_kind);
        assert_eq!(out.metadata, expected.metadata);
        assert!(out.elapsed.is_some());
    }

    #[tokio::test]
    async fn collect_preserves_json_body_without_duration_footer() {
        let tasks = Tasks::new();
        let original = Done::json(json!({"answer": 42}));
        let expected = original.text.clone();
        let id = tasks.spawn("typed", "{}", async move { original });
        let out = call(
            &TasksTool(tasks.clone()),
            json!({"action": "collect", "id": tasks.public_id(id)}),
        )
        .await;
        assert_eq!(out.text, expected);
        assert_eq!(out.output_kind, crate::tool::OutputKind::Json);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out.text).unwrap(),
            json!({"answer": 42})
        );
        assert!(out.elapsed.is_some());
    }

    /// The blocking form is the model's only way to wait.
    #[tokio::test]
    async fn collect_waits_for_a_slow_task() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "{}", async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            Done::ok("eventually")
        });
        let t = TasksTool(tasks.clone());

        let out = call(
            &t,
            json!({ "action": "collect", "id": tasks.public_id(id) }),
        )
        .await;

        assert_eq!(
            out.text,
            format!(
                "eventually\n\nTask duration: {}",
                crate::fmt::tool_duration(out.elapsed.unwrap())
            )
        );
        assert!(out.elapsed.unwrap() >= Duration::from_millis(250));
    }

    #[tokio::test]
    async fn collect_now_does_not_wait() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "{}", async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Done::ok("")
        });
        let t = TasksTool(tasks.clone());

        let out = call(
            &t,
            json!({ "action": "collect", "id": tasks.public_id(id), "now": true }),
        )
        .await;

        // Queued or running depending on whether a slot came free in the
        // instant between; either way it reported instead of waiting.
        assert!(
            out.text.contains("queued") || out.text.contains("running"),
            "{}",
            out.text
        );
    }

    /// A direct check of running work is held until the task ends and then
    /// answers with its result; with `poll_wait` off it answers at once.
    #[tokio::test(start_paused = true)]
    async fn a_direct_poll_is_held_until_the_task_ends() {
        for poll_wait in [Some(Duration::from_secs(120)), None] {
            let tasks = Tasks::new();
            tasks.set_poll_wait(poll_wait);
            let id = tasks.spawn("bash", "{}", async {
                tokio::time::sleep(Duration::from_secs(40)).await;
                Done::ok("built")
            });
            let t = TasksTool(tasks.clone());
            let args = json!({ "action": "collect", "id": tasks.public_id(id), "now": true });
            let started = tokio::time::Instant::now();
            let out = t.run(args.clone(), &ctx()).await;
            let batch = crate::scheduling::Batch::new(1, crate::inbox::Inbox::new(), tasks.clone());
            let done = batch.resolve("tasks", &args.to_string(), out).await;
            if poll_wait.is_some() {
                assert_eq!(started.elapsed(), Duration::from_secs(40));
                assert!(done.text.starts_with("built"), "{}", done.text);
            } else {
                assert_eq!(started.elapsed(), Duration::ZERO);
                assert!(done.text.contains("\"ready\":false"), "{}", done.text);
            }
        }
    }

    /// The setting travels with the catalog: it sets the table's policy and
    /// the description says which applies.
    #[test]
    fn configuring_poll_wait_rewrites_the_description() {
        let tasks = Tasks::new();
        let t = TasksTool(tasks.clone());
        let def = t.definition();
        assert!(def.description.contains("is held"), "{}", def.description);
        assert!(t.configure(&BuiltinSettings::default(), &def).is_none());
        let off = BuiltinSettings {
            poll_wait: None,
            ..BuiltinSettings::default()
        };
        let (_, def) = t.configure(&off, &def).unwrap();
        assert_eq!(tasks.poll_wait(), None);
        assert!(!def.description.contains("is held"), "{}", def.description);
        assert_eq!(spoken_wait(Duration::from_secs(120)), "2 minutes");
        assert_eq!(spoken_wait(Duration::from_secs(45)), "45 seconds");
    }

    /// A failed task collects as an error, so the model reacts to it rather
    /// than reading a failure as prose.
    #[tokio::test]
    async fn a_failed_task_collects_as_an_error() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "{}", async { Done::err("exit 1") });
        let t = TasksTool(tasks.clone());

        let out = call(
            &t,
            json!({ "action": "collect", "id": tasks.public_id(id) }),
        )
        .await;

        assert!(out.is_error);
        assert_eq!(
            out.text,
            format!(
                "exit 1\n\nTask duration: {}",
                crate::fmt::tool_duration(out.elapsed.unwrap())
            )
        );
    }

    #[tokio::test]
    async fn cancelling_then_collecting_says_cancelled_rather_than_hanging() {
        let tasks = Tasks::new();
        let id = tasks.spawn("bash", "{}", async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Done::ok("")
        });
        let t = TasksTool(tasks.clone());

        let cancelled = call(&t, json!({ "action": "cancel", "id": tasks.public_id(id) })).await;
        assert!(!cancelled.is_error, "{}", cancelled.text);

        let out = call(
            &t,
            json!({ "action": "collect", "id": tasks.public_id(id) }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("cancelled"), "{}", out.text);
    }

    #[tokio::test(start_paused = true)]
    async fn collecting_later_keeps_runtime_and_all_result_fields() {
        let tasks = Tasks::new();
        let (release, wait) = tokio::sync::oneshot::channel();
        let mut original = Done::err("original output").with_images(vec![crate::item::Image {
            media_type: "image/png".into(),
            data: "image bytes".into(),
        }]);
        original.presentation = Some(crate::tool::ToolPresentation::Diff(crate::tool::Diff {
            added: 1,
            removed: 0,
            lines: Vec::new(),
            path: None,
        }));
        // What it did comes along too: a background command's commits.
        let mut original = original.with_commits(vec![crate::tool::Commit {
            hash: "1a2b3c4".into(),
            branch: Some("main".into()),
            subject: "Made in the background".into(),
            body: String::new(),
            author: String::new(),
            email: String::new(),
            date: String::new(),
            files: Vec::new(),
            files_omitted: 0,
            added: 0,
            removed: 0,
        }]);
        let result = original.clone();
        let id = tasks.spawn("draw", "{}", async move {
            wait.await.unwrap();
            result
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(90)).await;
        release.send(()).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(600)).await;

        let t = TasksTool(tasks.clone());
        let out = call(&t, json!({"action": "collect", "id": tasks.public_id(id)})).await;
        original.text.push_str("\n\nTask duration: 1m30s");
        original.elapsed = Some(Duration::from_secs(90));
        assert_eq!(out, original);
        assert_eq!(t.0.elapsed(id), out.elapsed);
        assert!(
            call(&t, json!({"action": "collect", "id": tasks.public_id(id)}))
                .await
                .is_error
        );
    }

    #[tokio::test(start_paused = true)]
    async fn collecting_a_cancelled_task_reports_its_time_until_cancellation() {
        let tasks = Tasks::new();
        let id = tasks.spawn("sleep", "{}", std::future::pending());
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(tasks.cancel(id));
        tokio::time::advance(Duration::from_secs(600)).await;
        let out = call(
            &TasksTool(tasks.clone()),
            json!({"action": "collect", "id": tasks.public_id(id)}),
        )
        .await;
        assert!(out.is_error);
        assert_eq!(out.elapsed, Some(Duration::from_secs(30)));
        assert_eq!(
            out.text,
            format!(
                "task {} was cancelled\n\nTask duration: 30s",
                tasks.public_id(id)
            )
        );
    }

    #[tokio::test]
    async fn copied_receipts_cannot_collect_or_cancel_colliding_fork_tasks() {
        let source = TasksTool(Tasks::new());
        let fork = TasksTool(Tasks::new());
        let source_id = source.0.spawn("bash", "source", std::future::pending());
        let fork_id = fork.0.spawn("bash", "fork", std::future::pending());
        assert_eq!(source_id, 1);
        assert_eq!(fork_id, 1);
        let source_receipt = source.0.promote(source_id);
        let copied: serde_json::Value = serde_json::from_str(&source_receipt.text).unwrap();
        let source_handle = copied["future_id"].as_str().unwrap();
        let fork_handle = fork.0.public_id(fork_id);
        assert_ne!(source_handle, fork_handle);
        for (owner, foreign) in [(&fork, source_handle), (&source, fork_handle.as_str())] {
            for args in [
                json!({"action": "collect", "id": foreign}),
                json!({"action": "collect", "id": foreign, "now": true}),
                json!({"action": "cancel", "id": foreign}),
            ] {
                let ToolOut::Done(out) = owner.run(args, &ctx()).await else {
                    panic!("foreign receipt started waiting for unrelated work");
                };
                assert!(out.is_error);
                assert!(out.text.contains("different or expired"), "{}", out.text);
            }
        }
        for owner in [&source, &fork] {
            for legacy in [json!(1), json!("1")] {
                for action in ["collect", "cancel"] {
                    let out = call(owner, json!({"action": action, "id": legacy})).await;
                    assert!(out.is_error);
                    assert!(out.text.contains("legacy numeric"), "{}", out.text);
                }
            }
            assert!(matches!(
                owner.0.state(1),
                Some(State::Queued | State::Running)
            ));
            assert!(owner.0.list()[0].starts_with(&owner.0.public_id(1)));
        }
        assert!(
            !call(&source, json!({"action": "cancel", "id": source_handle}))
                .await
                .is_error
        );
        assert!(
            !call(&fork, json!({"action": "cancel", "id": fork_handle}))
                .await
                .is_error
        );
    }

    #[tokio::test]
    async fn an_unknown_id_is_an_error_not_a_wait() {
        let t = TasksTool(Tasks::new());
        let out = call(&t, json!({ "action": "collect", "id": t.0.public_id(99) })).await;
        assert!(out.is_error);
        assert!(
            out.text.contains(&format!("no task {}", t.0.public_id(99))),
            "{}",
            out.text
        );
    }
}
