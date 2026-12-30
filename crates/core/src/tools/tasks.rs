//! The model's verb for work the runtime is still finishing.
//!
//! Deferring is useless without a way back to the result, and a model has no
//! sleep primitive — so `collect` observes by default. A caller can limit its
//! observation without cancelling the work. Queued input does not end the wait.

use async_trait::async_trait;
use serde::Deserialize;
use std::time::Duration;

use crate::task::Tasks;
use crate::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};

const DEFAULT_TAIL_LINES: usize = 40;
const MAX_TAIL_LINES: usize = 200;

#[derive(Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    id: Option<serde_json::Value>,
    /// Return whatever the state is instead of waiting for it.
    #[serde(default)]
    now: bool,
    wait_ms: Option<u64>,
    lines: Option<usize>,
}

pub struct TasksTool(pub Tasks);

impl TasksTool {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "tasks".into(),
            description: "Inspect and collect work started in the background. \
                 `list` shows what is open; `status` inspects one task without consuming its result; \
                 `tail` reads recent retained output without waiting; `collect` returns a task's result, \
                 including its duration. It waits until ready by default. `wait_ms` limits only \
                 the wait, not the work; `now: true` checks immediately. A pending result keeps \
                 the original ID. `cancel` stops the named work."
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "status", "tail", "collect", "cancel"],
                        "description": "What to do."
                    },
                    "id": {
                        "type": "string",
                        "description": "The owner-qualified future_id string, for status, tail, collect and cancel. Legacy numeric IDs are not accepted."
                    },
                    "lines": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TAIL_LINES,
                        "default": DEFAULT_TAIL_LINES,
                        "description": "For tail: at most this many lines of retained live output."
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

#[async_trait]
impl Tool for TasksTool {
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
                match self.0.inspect(id) {
                    Some(entry) => ToolOut::Done(Done::json(entry)),
                    None => ToolOut::err(format!("no task {}", self.0.public_id(id))),
                }
            }

            "tail" => {
                let Some(handle) = args.id else {
                    return ToolOut::err("tail needs an id");
                };
                let id = match parse_id(&self.0, &handle) {
                    Ok(id) => id,
                    Err(error) => return ToolOut::err(error),
                };
                let lines = args.lines.unwrap_or(DEFAULT_TAIL_LINES);
                if !(1..=MAX_TAIL_LINES).contains(&lines) {
                    return ToolOut::err(format!("tail needs 1 to {MAX_TAIL_LINES} lines"));
                }
                let Some(output) = self.0.activity().output(id) else {
                    return ToolOut::err(format!(
                        "no live output for task {}",
                        self.0.public_id(id)
                    ));
                };
                let text = output.tail(lines);
                // An explicit value preserves text even when it is empty.
                ToolOut::Done(Done::ok(text.clone()).with_value(serde_json::Value::String(text)))
            }

            "collect" => {
                let Some(handle) = args.id else {
                    return ToolOut::err("collect needs an id");
                };
                let id = match parse_id(&self.0, &handle) {
                    Ok(id) => id,
                    Err(error) => return ToolOut::err(error),
                };
                if args.now || args.wait_ms == Some(0) {
                    return ToolOut::Done(collected(self.0.collect_now(id)));
                }
                let limit = args.wait_ms.map(Duration::from_millis);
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
                "unknown action `{other}` (list, status, tail, collect, cancel)"
            )),
        }
    }
}

fn parse_id(tasks: &Tasks, value: &serde_json::Value) -> Result<u64, String> {
    match value {
        serde_json::Value::String(handle) => {
            let id = tasks.parse_public_id(handle)?;
            if !tasks.visible(id) {
                return Err(format!("no task {handle}"));
            }
            Ok(id)
        }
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
    async fn tail_reads_live_output_as_text_without_observing_the_result() {
        use crate::task::output::{Stream, Writer};

        let tasks = Tasks::new();
        let (printed, ready) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let id = tasks.spawn("script", "{}", async move {
            Writer::current(Stream::Stdout).write(b"discard\n");
            Writer::current(Stream::Stderr).write("猫\n".repeat(40).as_bytes());
            printed.send(()).unwrap();
            finished.await.unwrap();
            Done::ok("not live output")
        });
        ready.await.unwrap();
        let activity = tasks.activity();
        let t = TasksTool(tasks.clone());
        let handle = tasks.public_id(id);
        let out = call(&t, json!({"action": "tail", "id": handle})).await;
        assert_eq!(out.text, "猫\n".repeat(40));
        assert_eq!(out.code_value(true).unwrap(), json!(out.text));
        let out = call(&t, json!({"action": "tail", "id": handle, "lines": 1})).await;
        assert_eq!(out.text, "猫\n");
        assert_eq!(activity.waited_on(), None);
        for invalid in [0, MAX_TAIL_LINES + 1] {
            let invalid_args = json!({"action": "tail", "id": handle, "lines": invalid});
            assert!(call(&t, invalid_args).await.is_error);
        }
        finish.send(()).unwrap();
        let result = call(&t, json!({"action": "collect", "id": handle})).await;
        assert!(result.text.starts_with("not live output"));
    }

    #[tokio::test]
    async fn tail_returns_empty_text_for_withheld_output_and_rejects_other_owners() {
        use crate::task::output::{Stream, Writer, withhold};

        let tasks = Tasks::new();
        let (printed, ready) = tokio::sync::oneshot::channel();
        let id = withhold(async {
            tasks.spawn("script", "{}", async move {
                Writer::current(Stream::Stdout).write(b"secret");
                printed.send(()).unwrap();
                Done::ok("checked result")
            })
        })
        .await;
        ready.await.unwrap();
        let args = json!({"action": "tail", "id": tasks.public_id(id)});
        let out = call(&TasksTool(tasks), args.clone()).await;
        assert_eq!(out.text, "");
        assert_eq!(out.code_value(true).unwrap(), json!(""));
        let foreign = call(&TasksTool(Tasks::new()), args).await;
        assert!(foreign.is_error);
    }

    #[tokio::test]
    async fn a_guessed_foreground_id_cannot_be_observed_or_cancelled() {
        let tasks = Tasks::new();
        let id = tasks.spawn_foreground(
            "bash",
            "{}",
            std::future::pending(),
            tokio::time::Instant::now(),
        );
        let handle = tasks.public_id(id);
        let tool = TasksTool(tasks);
        for action in ["tail", "status", "cancel", "collect"] {
            let out = call(&tool, json!({"action": action, "id": handle, "now": true})).await;
            assert!(out.is_error && out.text.contains("no task"), "{}", out.text);
        }
        assert!(tool.0.cancel(id));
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
        let args = json!({"action": "collect", "id": tasks.public_id(id)});
        let t = TasksTool(tasks);
        let out = call(&t, args.clone()).await;
        assert_eq!(out.text, content);
        assert_eq!(out.output_kind, expected.output_kind);
        assert_eq!(out.metadata, expected.metadata);
        assert!(out.elapsed.is_some());

        let again = call(&t, args).await;
        assert_eq!(
            again.code_value(true).unwrap(),
            out.code_value(true).unwrap()
        );
        assert_eq!(again, out);
    }

    #[tokio::test]
    async fn collect_preserves_json_body_without_duration_footer() {
        let tasks = Tasks::new();
        let original = Done::json(json!({"answer": 42}));
        let expected = original.text.clone();
        let id = tasks.spawn("typed", "{}", async move { original });
        let args = json!({"action": "collect", "id": tasks.public_id(id)});
        let t = TasksTool(tasks);
        let out = call(&t, args.clone()).await;
        assert_eq!(out.text, expected);
        assert_eq!(out.output_kind, crate::tool::OutputKind::Json);
        assert_eq!(out.code_value(true).unwrap(), json!({"answer": 42}));
        assert!(out.elapsed.is_some());

        let again = call(&t, args).await;
        assert_eq!(again.code_value(true).unwrap(), json!({"answer": 42}));
        assert_eq!(again, out);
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

    /// A collect that finds a task still running makes it waited on until it
    /// is collected, and names the requests its agent owes, if any: ending
    /// that agent's turn answers them (docs/specs/agents.md).
    #[tokio::test]
    async fn a_pending_collect_marks_the_task_waited_on_and_names_held_requests() {
        let tasks = Tasks::new();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let id = tasks.spawn("bash", "{}", async {
            let _ = finished.await;
            Done::ok("built")
        });
        let activity = tasks.activity();
        let t = TasksTool(tasks.clone());
        let collect_now = json!({ "action": "collect", "id": tasks.public_id(id), "now": true });

        assert_eq!(activity.waited_on(), None, "starting it is not waiting on it");
        let out = call(&t, collect_now.clone()).await;
        assert!(!out.text.contains("hint"), "the root's wording: {}", out.text);
        assert_eq!(activity.waited_on(), Some(tasks.public_id(id)));

        activity.set_requests(vec![7]);
        let out = call(&t, collect_now.clone()).await;
        assert!(
            out.text.contains("Your answer to request #7 waits for it"),
            "{}",
            out.text
        );
        activity.forget_waits();
        assert_eq!(activity.waited_on(), None);
        call(&t, collect_now).await;

        finish.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while matches!(
                tasks.state(id),
                Some(crate::task::State::Queued | crate::task::State::Running)
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            activity.waited_on(),
            Some(tasks.public_id(id)),
            "finished, its notice not delivered: still outstanding"
        );
        let out = call(
            &t,
            json!({ "action": "collect", "id": tasks.public_id(id) }),
        )
        .await;
        assert!(out.text.starts_with("built"), "{}", out.text);
        assert_eq!(activity.waited_on(), None, "collected");
    }

    #[tokio::test]
    async fn a_service_receipt_guides_readiness_even_with_an_outstanding_request() {
        let tasks = Tasks::new();
        tasks.activity().set_requests(vec![7]);
        let id = tasks.spawn(
            "bash",
            r#"{"command":"server","background":true,"service":true}"#,
            std::future::pending(),
        );
        let receipt = tasks.promote(id);
        assert!(!receipt.is_error);
        let value: serde_json::Value = serde_json::from_str(&receipt.text).unwrap();
        assert_eq!(value["future_id"], tasks.public_id(id));
        let hint = value["hint"].as_str().unwrap();
        assert!(hint.contains("Check readiness"), "{hint}");
        assert!(
            hint.contains("job.status()") && hint.contains("job.tail(40)"),
            "{hint}"
        );
        assert!(
            !hint.contains("collect this task before answering"),
            "{hint}"
        );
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
    async fn copied_receipts_cannot_access_colliding_fork_tasks() {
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
                json!({"action": "tail", "id": foreign}),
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
