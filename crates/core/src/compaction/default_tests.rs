use super::*;
use crate::provider::ToolSpec;
use crate::{Opaque, Usage};

struct RecordingCx {
    conversation: AuxiliaryRequest,
    seen: Vec<AuxiliaryRequest>,
    reply: Vec<Item>,
    fail: bool,
    stall: bool,
    structured: bool,
}

#[async_trait]
impl InterceptorCx for RecordingCx {
    fn conversation(&self) -> Option<&AuxiliaryRequest> {
        Some(&self.conversation)
    }
    fn supports_json_schema(&self) -> bool {
        self.structured
    }
    async fn complete(&mut self, request: AuxiliaryRequest) -> Result<Response> {
        self.seen.push(request);
        if self.stall {
            std::future::pending::<()>().await;
        }
        if self.fail {
            bail!("context_length_exceeded: fixture refusal");
        }
        Ok(Response {
            items: self.reply.clone(),
            usage: Usage {
                input: 5200,
                cached_input: 5000,
                output: 40,
                ..Default::default()
            },
            ttft: None,
        })
    }
}

fn fixture() -> (Vec<Item>, RecordingCx) {
    let history = vec![
        Item::user("Keep the repository's constraints"),
        Item::assistant("old work 🦀 ".repeat(20000)),
        Item::Reasoning {
            text: "old reasoning".into(),
            opaque: Some(Opaque::new(
                "fixture",
                "model",
                serde_json::json!({"native":"unchanged"}),
            )),
        },
        Item::assistant("old answer"),
        Item::user("Finish the current work"),
        Item::ToolCall {
            id: "call".into(),
            name: "read".into(),
            args: r#"{"path":"note"}"#.into(),
            opaque: None,
        },
        Item::ToolResult {
            id: "call".into(),
            output: "complete recent output".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            elapsed: None,
            presentation: None,
            synthetic: None,
            images: vec![crate::item::Image {
                media_type: "image/png".into(),
                data: "native image".into(),
            }],
        },
    ];
    let mut materialized = vec![Item::user("generated skill context")];
    materialized.extend_from_slice(&history);
    let cx = RecordingCx {
        conversation: AuxiliaryRequest {
            model: Some("model".into()),
            effort: Some("high".into()),
            system: "unchanged main instructions".into(),
            items: materialized,
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "read a file".into(),
                parameters: serde_json::json!({"type":"object"}),
            }],
            ..Default::default()
        },
        seen: vec![],
        reply: vec![Item::assistant("A complete checkpoint")],
        fail: false,
        stall: false,
        structured: true,
    };
    (history, cx)
}

#[tokio::test]
async fn default_uses_one_generation_with_the_full_unchanged_prefix() {
    let (history, mut cx) = fixture();
    assert!(serde_json::to_vec(&history).unwrap().len() > SUMMARY_BYTES * 3);
    let compacted = LlmCompactor::default()
        .compact(&history, &mut cx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        cx.seen.len(),
        1,
        "default must not silently chunk a large input"
    );
    let sent = &cx.seen[0];
    assert_eq!(sent.model, cx.conversation.model);
    assert_eq!(sent.system, cx.conversation.system);
    assert_eq!(sent.tools[0].name, cx.conversation.tools[0].name);
    assert_eq!(
        sent.tools[0].parameters,
        cx.conversation.tools[0].parameters
    );
    assert_eq!(&sent.items[..sent.items.len() - 1], cx.conversation.items);
    assert!(
        matches!(sent.items.last(), Some(Item::Message { role: Role::User, text, .. }) if text.contains("Do not continue the task"))
    );
    assert_eq!(sent.output.tool_choice, ToolChoice::None);
    assert!(sent.output.json_schema.is_none());
    assert_eq!(
        sent.effort, cx.conversation.effort,
        "the conversation's effort keeps the summary request on its prompt cache"
    );
    assert!(compacted.contains(&Item::user("Finish the current work")));
    assert!(compacted.ends_with(&history[5..]));
    assert!(!compacted.contains(&Item::user("generated skill context")));
    assert!(crate::encode::is_sendable(&compacted));
}

#[tokio::test]
async fn both_engines_preserve_nonhuman_input_from_base_history_not_generated_context() {
    for engine in [Engine::Default, Engine::Chunked] {
        for origin in [
            crate::item::MessageOrigin::Agent,
            crate::item::MessageOrigin::Runtime,
        ] {
            let (mut history, mut cx) = fixture();
            for item in &mut history {
                if let Item::Message {
                    role: Role::User,
                    origin: provenance,
                    ..
                } = item
                {
                    *provenance = Some(origin);
                }
            }
            cx.conversation.items = vec![Item::user("generated skill context")];
            cx.conversation.items.extend_from_slice(&history);
            let compacted = build(Config {
                engine,
                ..Default::default()
            })
            .lock()
            .await
            .compact(&history, &mut cx)
            .await
            .unwrap()
            .unwrap();
            assert_eq!(compacted[1], history[4]);
            assert!(!compacted.contains(&history[0]));
            assert!(compacted.ends_with(&history[5..]));
            assert!(!compacted.contains(&Item::user("generated skill context")));
            assert!(crate::encode::is_sendable(&compacted));
        }
    }
}

#[tokio::test]
async fn both_engines_keep_human_priority_over_newer_agent_and_runtime_feedback() {
    for engine in [Engine::Default, Engine::Chunked] {
        let (mut history, mut cx) = fixture();
        let feedback = [
            Item::user_from("agent note", Some(crate::item::MessageOrigin::Agent)),
            Item::user_from("runtime note", Some(crate::item::MessageOrigin::Runtime)),
        ];
        history.extend_from_slice(&feedback);
        history.extend((0..40).map(|step| Item::assistant(format!("completed step {step}"))));
        cx.conversation.items = history.clone();
        let compacted = build(Config {
            engine,
            ..Default::default()
        })
        .lock()
        .await
        .compact(&history, &mut cx)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(compacted[1], history[4]);
        assert!(feedback.iter().all(|item| !compacted.contains(item)));
        assert!(compacted.ends_with(&history[history.len() - 1..]));
        assert!(crate::encode::is_sendable(&compacted));
    }
}

#[tokio::test]
async fn default_never_switches_engines_after_a_failed_request() {
    let (history, mut cx) = fixture();
    cx.fail = true;
    let error = LlmCompactor::default()
        .compact(&history, &mut cx)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("context_length_exceeded"));
    assert_eq!(cx.seen.len(), 1);
}

#[tokio::test]
async fn structured_summary_is_opt_in_and_validated_before_replacement() {
    let (history, mut cx) = fixture();
    cx.reply = vec![Item::assistant(
        r#"{"summary":"Preserve decisions and next steps"}"#,
    )];
    let mut compactor = LlmCompactor {
        structured_output: true,
        ..Default::default()
    };
    let compacted = compactor.compact(&history, &mut cx).await.unwrap().unwrap();
    assert_eq!(cx.seen.len(), 1);
    let format = cx.seen[0].output.json_schema.as_ref().unwrap();
    assert_eq!(format.schema["additionalProperties"], false);
    assert_eq!(format.schema["required"], serde_json::json!(["summary"]));
    assert_eq!(
        compacted[0],
        Item::user_from(
            format!("{SUMMARY_PREFIX}Preserve decisions and next steps"),
            Some(crate::item::MessageOrigin::Compaction),
        )
    );
    for text in [
        "not JSON",
        r#"{"summary":""}"#,
        r#"{"summary":"  "}"#,
        r#"{"summary":42}"#,
        r#"{"summary":"ok","extra":"no"}"#,
        "```json\n{\"summary\":\"ok\"}\n```",
    ] {
        cx.reply = vec![Item::assistant(text)];
        assert!(
            compactor.compact(&history, &mut cx).await.is_err(),
            "accepted {text}"
        );
    }
    cx.structured = false;
    cx.seen.clear();
    assert!(
        compactor
            .compact(&history, &mut cx)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not support")
    );
    assert!(cx.seen.is_empty());
}

#[tokio::test]
async fn chunked_structured_summaries_keep_the_bounded_request_contract() {
    let (history, mut cx) = fixture();
    cx.reply = vec![Item::assistant(
        r#"{"summary":"Checkpoint from a fragment"}"#,
    )];
    let compacted = ChunkedCompactor {
        structured_output: true,
        ..Default::default()
    }
    .compact(&history, &mut cx)
    .await
    .unwrap()
    .unwrap();
    assert!(cx.seen.len() > 1);
    for request in &cx.seen {
        assert!(serde_json::to_vec(&request.items).unwrap().len() <= SUMMARY_BYTES);
        assert!(request.output.json_schema.is_some());
        assert_eq!(request.output.tool_choice, ToolChoice::None);
        assert!(request.system.contains("JSON object"));
    }
    assert_eq!(
        compacted[0],
        Item::user_from(
            format!("{SUMMARY_PREFIX}Checkpoint from a fragment"),
            Some(crate::item::MessageOrigin::Compaction),
        )
    );
    assert!(compacted.ends_with(&history[5..]));
}

#[tokio::test]
async fn empty_oversized_or_tool_call_summaries_are_never_installed() {
    let (history, mut cx) = fixture();
    for reply in [
        vec![],
        vec![Item::assistant(" ")],
        vec![Item::assistant("x".repeat(SUMMARY_BYTES))],
        vec![Item::assistant("looks valid"), history[5].clone()],
    ] {
        cx.seen.clear();
        cx.reply = reply;
        assert!(
            LlmCompactor::default()
                .compact(&history, &mut cx)
                .await
                .is_err()
        );
        assert_eq!(cx.seen.len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn default_cancellation_and_deadline_never_launch_more_requests() {
    for cancel in [false, true] {
        let (history, mut cx) = fixture();
        cx.stall = true;
        let mut compactor = LlmCompactor::default();
        if cancel {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), compactor.compact(&history, &mut cx))
                    .await
                    .is_err()
            );
        } else {
            let started = tokio::time::Instant::now();
            let error = compactor.compact(&history, &mut cx).await.unwrap_err();
            assert!(format!("{error:#}").contains("timed out"));
            assert_eq!(started.elapsed(), SUMMARY_TIMEOUT);
        }
        assert_eq!(cx.seen.len(), 1);
    }
}

#[tokio::test]
async fn shape_sets_the_prompt_and_the_verbatim_tail() {
    let (history, mut cx) = fixture();
    cx.reply = vec![Item::assistant("checkpoint")];
    let config = Config {
        prompt: Prompt::Checkpoint,
        summary_chars: Some(5000),
        tail_items: Some(1),
        ..Default::default()
    };
    config.validate().unwrap();
    let mut compactor = LlmCompactor {
        structured_output: false,
        shape: config.shape(),
    };
    let compacted = compactor.compact(&history, &mut cx).await.unwrap().unwrap();
    let Some(Item::Message { text, .. }) = cx.seen[0].items.last() else {
        panic!("summary instruction")
    };
    assert!(text.starts_with(CHECKPOINT_PROMPT));
    assert!(text.contains("under 5000 characters"));
    let newest = newest_exchange(&history);
    assert_eq!(
        &compacted[compacted.len() - (history.len() - newest)..],
        &history[newest..]
    );
    assert!(compacted.len() <= 2 + history.len() - newest);
    assert!(
        Config {
            tail_bytes: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}

fn result(id: &str, output: &str) -> [Item; 2] {
    [
        Item::ToolCall {
            id: id.into(),
            name: "bash".into(),
            args: r#"{"command":"cat big"}"#.into(),
            opaque: None,
        },
        Item::ToolResult {
            id: id.into(),
            output: output.into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            elapsed: None,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        },
    ]
}

#[test]
fn the_ledger_keeps_each_file_once_at_its_last_touch_and_remembers_writes() {
    let mut ledger = Grounding::default();
    ledger.touch("write", "/a".into(), true);
    ledger.touch("read", "/b".into(), true);
    ledger.touch("read.text", "/a".into(), true);
    ledger.touch("bash", "/c".into(), true);
    let files: Vec<_> = ledger.files.iter().map(|f| (f.path.as_str(), f.modified)).collect();
    assert_eq!(files, [("/b", false), ("/a", true)]);
}

#[test]
fn masking_previews_old_results_keeps_the_rest_and_declines_when_it_frees_little() {
    let mut history = vec![Item::user("work")];
    history.extend(result("old", &"x".repeat(50_000)));
    history.push(Item::assistant("my own words stay"));
    history.extend(result("new", &"y".repeat(50_000)));
    let tail_at = 4;
    let masked = mask(&history, tail_at).unwrap();
    assert_eq!(masked.len(), history.len());
    assert_eq!(masked[..2], history[..2]);
    assert_eq!(masked[3..], history[3..]);
    let Item::ToolResult { output, .. } = &masked[2] else {
        panic!("result")
    };
    assert!(output.contains("\"compacted\":true"));
    assert!(crate::encode::is_sendable(&masked));
    // Masked once, nothing large is left before the tail: summarize instead.
    assert!(mask(&masked, tail_at).is_none());
}

#[tokio::test]
async fn grounding_appends_the_ledger_current_files_and_a_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "fn exact() {}\n").unwrap();
    let mut ledger = Grounding {
        scratchpad: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    ledger.touch("read", "/elsewhere/notes.md".into(), true);
    ledger.touch("edit", file.display().to_string(), true);
    ledger.touch("write", "/remote/x.rs".into(), false);
    let shape = Shape {
        reground: true,
        ..Default::default()
    };
    let mut replaced = vec![Item::user("work")];
    replaced.extend(result("c", "error: exact message"));
    let out = ground("summary".into(), &replaced, &shape, Some(ledger.clone())).await;
    assert!(out.starts_with("summary\n\n## Files"));
    assert!(out.contains("/elsewhere/notes.md"));
    assert!(out.contains("/remote/x.rs"));
    assert!(out.contains("fn exact() {}"));
    let path = out.split("is in ").nth(1).unwrap().split(". For exact").next().unwrap();
    assert!(std::fs::read_to_string(path).unwrap().contains("error: exact message"));
    let off = Shape::default();
    assert_eq!(ground("summary".into(), &replaced, &off, Some(ledger)).await, "summary");
}
