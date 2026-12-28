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
            let compacted = EngineSettings {
                engine,
                ..Default::default()
            }
            .build()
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
        let compacted = EngineSettings {
            engine,
            ..Default::default()
        }
        .build()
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

fn provider() -> crate::provider::ProviderId {
    crate::provider::ProviderId::new("anthropic", "default")
}

fn shaped(yaml: &str) -> Shape {
    let config: Config = serde_json::from_str(yaml).unwrap();
    config.validate().unwrap();
    config.strategies().resolve(&provider(), "model")
}

#[test]
fn strategy_settings_default_to_the_unchanged_behaviour() {
    let shape = Config::default().strategies().resolve(&provider(), "model");
    assert_eq!(shape, Shape::default());
    assert_eq!(shape.prompt, Prompt::Default);
    assert_eq!(
        (shape.summary_chars, shape.tail_items, shape.tail_bytes),
        (12_000, 32, 32 * 1024)
    );
    assert!(!shape.file_ledger && !shape.transcript && !shape.mask);
    assert_eq!(shape.reattach_bytes, 0);
    assert!(!Config::default().strategies().grounded());
    // The default instruction, byte for byte as before the settings existed:
    // it is the last item of a cached request.
    assert_eq!(
        shape.prompt(),
        "Summarize the earlier conversation for another model continuing the work. Preserve \
         decisions, constraints, relevant paths, commands and their results, unresolved \
         problems, and the current plan. Be concise (under 12000 characters). Return only the \
         summary."
    );
}

#[test]
fn overrides_select_strategies_and_replace_whole_option_blocks() {
    let config: Config = serde_json::from_str(
        r#"{"strategies": {"summary": {"prompt": "checkpoint", "chars": 9000},
             "chunked": {"structured_output": true}, "mask": {"min_freed_percent": 45}},
             "checkpoint": {"tail": {"items": 10, "bytes": 100}, "file_ledger": {}},
             "overrides": [
               {"provider": {"type": "anthropic"}, "strategy": "mask",
                "checkpoint": {"tail": {"items": 20}}},
               {"provider": {"type": "anthropic"}, "model": "model", "strategy": "chunked",
                "strategies": {"chunked": {"chars": 8000}}, "checkpoint": {"file_ledger": null},
                "trigger_tokens": 100000},
               {"provider": {"type": "other"}, "checkpoint": {"reattach": {"bytes": 4096}}}] }"#,
    )
    .unwrap();
    config.validate().unwrap();
    let strategies = config.strategies();
    let shape = strategies.resolve(&provider(), "model");
    assert_eq!(shape.summary_engine, Some(Engine::Chunked));
    assert_eq!(shape.summary_chars, 8000);
    assert_eq!(
        shape.prompt,
        Prompt::Default,
        "inactive summary options are ignored"
    );
    assert!(!shape.structured_output, "chunked is replaced, not merged");
    assert!(!shape.mask && !shape.file_ledger);
    assert_eq!((shape.tail_items, shape.tail_bytes), (20, RECENT_BYTES));
    let other_model = strategies.resolve(&provider(), "another");
    assert!(other_model.mask && other_model.file_ledger);
    assert_eq!(other_model.mask_min_freed_percent, 45);
    assert_eq!(other_model.summary_engine, Some(Engine::Default));
    let elsewhere = strategies.resolve(&crate::provider::ProviderId::new("x", "y"), "model");
    assert_eq!(elsewhere.summary_chars, 9000);
    assert_eq!((elsewhere.tail_items, elsewhere.tail_bytes), (10, 100));
    assert!(strategies.grounded());
    assert_eq!(
        config.triggers().resolve(&provider(), "model"),
        Trigger::Tokens(100_000)
    );
}

#[test]
fn strategy_settings_are_validated_in_every_scope() {
    for yaml in [
        r#"{"strategies":{"summary":{"chars":0}}}"#,
        r#"{"strategies":{"chunked":{"chars":30000}}}"#,
        r#"{"checkpoint":{"tail":{"items":0}}}"#,
        r#"{"checkpoint":{"tail":{"bytes":0}}}"#,
        r#"{"checkpoint":{"reattach":{"file_bytes":0}}}"#,
        r#"{"strategies":{"mask":{"min_freed_percent":0}}}"#,
        r#"{"strategies":{"mask":{"min_freed_percent":101}}}"#,
        r#"{"checkpoint":{"reattach":{"bytes":70000}}}"#,
        r#"{"overrides":[{"provider":{"type":"a"},"checkpoint":{"tail":{"items":0}}}]}"#,
        r#"{"overrides":[{"provider":{"type":"a"}}]}"#,
        r#"{"strategies":{"summary":{"unknown_setting":1}}}"#,
        r#"{"strategy":"unknown"}"#,
    ] {
        let parsed = serde_json::from_str::<Config>(yaml);
        assert!(
            parsed.is_err() || parsed.unwrap().validate().is_err(),
            "accepted {yaml}"
        );
    }
}

#[tokio::test]
async fn the_prompt_and_its_length_reach_the_summary_request_as_its_last_item() {
    let (history, mut cx) = fixture();
    cx.reply = vec![Item::assistant("checkpoint")];
    let shape = shaped(r#"{"strategies":{"summary":{"prompt":"checkpoint","chars":5000}}}"#);
    LlmCompactor::default()
        .compact_with(&history, &shape, &mut cx)
        .await
        .unwrap()
        .unwrap();
    let request = &cx.seen[0];
    // Cache-friendly: the conversation is resent unchanged and the instruction
    // comes after it.
    assert_eq!(
        request.items[..request.items.len() - 1],
        cx.conversation.items[..]
    );
    let Some(Item::Message { text, .. }) = request.items.last() else {
        panic!("summary instruction")
    };
    assert!(text.starts_with(CHECKPOINT_PROMPT));
    assert!(text.contains("under 5000 characters"));
    let Some(Item::Message { text, .. }) = ChunkedCompactor::default()
        .compact_with(&history, &shape, &mut cx)
        .await
        .unwrap()
        .map(|h| h[0].clone())
    else {
        panic!("checkpoint")
    };
    assert!(text.contains("checkpoint"));
    assert!(cx.seen[1].system.starts_with(CHECKPOINT_PROMPT));
}

#[tokio::test]
async fn the_tail_settings_bound_the_verbatim_suffix() {
    let mut history = vec![Item::user("work")];
    for i in 0..10 {
        history.extend(result(&format!("c{i}"), "small"));
    }
    let (_, mut cx) = fixture();
    cx.reply = vec![Item::assistant("checkpoint")];
    let kept = |shape: &Shape| {
        let tail = recent_tail_within(&history, shape.tail_items, shape.tail_bytes);
        history.len() - tail
    };
    assert_eq!(
        kept(&Shape::default()),
        history.len(),
        "all of it fits the default"
    );
    assert_eq!(kept(&shaped(r#"{"checkpoint":{"tail":{"items":4}}}"#)), 4);
    assert_eq!(
        kept(&shaped(r#"{"checkpoint":{"tail":{"bytes":1}}}"#)),
        2,
        "the newest exchange whatever its size"
    );
    let compacted = LlmCompactor::default()
        .compact_with(
            &history,
            &shaped(r#"{"checkpoint":{"tail":{"items":4}}}"#),
            &mut cx,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(compacted.len(), 2 + 4);
    assert!(compacted.ends_with(&history[history.len() - 4..]));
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
    let files: Vec<_> = ledger
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.modified))
        .collect();
    assert_eq!(files, [("/b", false), ("/a", true)]);
}

#[test]
fn the_ledger_reads_direct_and_nested_file_calls_from_the_journal() {
    use crate::session::{ExecutionTrace, SessionRecord};
    let nested = |name: &str, args: &str, computer: &str| crate::tool::ExecutionCall {
        name: name.into(),
        arguments: args.into(),
        result: String::new(),
        is_error: false,
        computer: Some(computer.into()),
        elapsed_ms: None,
        images: 0,
    };
    let direct = |id: &str, name: &str, path: &str, computer: Option<&str>| {
        let [_, mut result] = result(id, "ok");
        let call = Item::ToolCall {
            id: id.into(),
            name: name.into(),
            args: format!(r#"{{"path":"{path}"}}"#),
            opaque: None,
        };
        if let Item::ToolResult { metadata, .. } = &mut result {
            metadata.computer = computer.map(Into::into);
        }
        [SessionRecord::Item(call), SessionRecord::Item(result)]
    };
    // As a script's trace keeps a large write: a cut, marked excerpt.
    let excerpt = format!(
        r#"{{"path":"big.rs","content":"{}… [truncated]"#,
        "x\\\"path\\\": ".repeat(300)
    );
    let mut records = Vec::new();
    records.extend(direct("1", "edit", "src/a.rs", None));
    records.extend(direct("9", "write", "/srv/attached.rs", Some("devbox")));
    records.extend([SessionRecord::Execution(ExecutionTrace {
        call_id: "2".into(),
        calls: vec![
            nested("read", r#"{"path":"../b.rs"}"#, "local"),
            nested("write", r#"{"path":"/srv/c.rs"}"#, "devbox"),
            nested("bash", r#"{"command":"cat d"}"#, "local"),
            nested("write", &excerpt, "local"),
            // A "path" value before the key is not the key.
            nested(
                "edit",
                r#"{"mode":"path","path":"real.rs","old":"xx… [truncated]"#,
                "local",
            ),
        ],
        omitted: Default::default(),
        presentation: None,
    })]);
    let mut ledger = Grounding::default();
    ledger.scan(&records, std::path::Path::new("/work/app"));
    let files: Vec<_> = ledger
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.modified, f.local))
        .collect();
    assert_eq!(
        files,
        [
            ("/work/app/src/a.rs", true, true),
            ("/srv/attached.rs", true, false),
            ("/work/b.rs", false, true),
            ("/srv/c.rs", true, false),
            ("/work/app/big.rs", true, true),
            ("/work/app/real.rs", true, true),
        ]
    );
}

#[test]
fn masking_previews_old_results_keeps_the_rest_and_declines_when_it_frees_little() {
    let mut history = vec![Item::user("work")];
    history.extend(result("old", &"x".repeat(50_000)));
    history.push(Item::assistant("my own words stay"));
    history.extend(result("new", &"y".repeat(50_000)));
    let tail_at = 4;
    let masked = mask(&history, tail_at, 30).unwrap();
    assert_eq!(masked.len(), history.len());
    assert_eq!(masked[..2], history[..2]);
    assert_eq!(masked[3..], history[3..]);
    let Item::ToolResult { output, .. } = &masked[2] else {
        panic!("result")
    };
    assert!(output.contains("\"compacted\":true"));
    assert!(crate::encode::is_sendable(&masked));
    // About half the history is freed: enough at 30%, not at 60%.
    assert!(mask(&history, tail_at, 60).is_none());
    // Masked once, nothing large is left before the tail: summarize instead.
    assert!(mask(&masked, tail_at, 30).is_none());
}

#[tokio::test]
async fn mask_first_replaces_history_without_a_summary_request_and_summarizes_when_it_cannot() {
    let mut history = vec![Item::user("work")];
    history.extend(result("old", &"x".repeat(50_000)));
    history.extend(result("new", "done"));
    let (_, mut cx) = fixture();
    cx.reply = vec![Item::assistant("checkpoint")];
    let shape = shaped(r#"{"strategy":"mask","checkpoint":{"tail":{"items":2}}}"#);
    for engine in [
        &mut LlmCompactor::default() as &mut dyn Compactor,
        &mut ChunkedCompactor::default(),
    ] {
        let masked = engine
            .compact_with(&history, &shape, &mut cx)
            .await
            .unwrap()
            .unwrap();
        assert!(cx.seen.is_empty(), "no model request");
        assert_eq!(masked.len(), history.len());
        let again = engine
            .compact_with(&masked, &shape, &mut cx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cx.seen.len(), 1, "nothing left to mask: a summary");
        assert!(is_checkpoint(&again[0]));
        cx.seen.clear();
    }
}

fn managed(config: &str) -> SharedCompactor {
    let config: Config = serde_json::from_str(config).unwrap();
    config.validate().unwrap();
    SharedCompactor::managed(crate::managed::Managed::fixed(build(config)))
}

#[tokio::test]
async fn mask_only_dispatch_keeps_the_masked_history_and_never_asks_for_a_summary() {
    let compactor = managed(
        r#"{"strategy":"mask", "strategies":{"mask":{"fallback":null}}, "checkpoint":{"tail":null}}"#,
    );
    let mut history = vec![Item::user("work")];
    history.extend(result("old", &"x".repeat(8000)));
    history.extend(result("new", "done"));
    let (_, mut cx) = fixture();
    let default_tail = managed(r#"{"strategy":"mask", "strategies":{"mask":{"fallback":null}}}"#);
    assert!(
        default_tail
            .compact(&history, &provider(), "model", &mut cx)
            .await
            .unwrap()
            .is_none()
    );
    let masked = compactor
        .compact(&history, &provider(), "model", &mut cx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(masked, mask(&history, 3, 30).unwrap());
    assert!(!masked.iter().any(is_checkpoint));
    assert!(
        compactor
            .compact(&masked, &provider(), "model", &mut cx)
            .await
            .unwrap()
            .is_none()
    );
    assert!(cx.seen.is_empty());
}

#[tokio::test]
async fn configured_mask_fallback_uses_its_own_summarizer_prompt_and_schema() {
    let compactor = managed(
        r#"{"strategy":"mask", "strategies":{"mask":{"fallback":{
        "strategy":"chunked", "summary":{"prompt":"checkpoint", "chars":6000, "structured_output":true}
    }}}}"#,
    );
    // The oversized prefix is assistant text, so masking cannot shrink it.
    let (history, mut cx) = fixture();
    cx.reply = vec![Item::assistant(r#"{"summary":"fallback checkpoint"}"#)];
    let replaced = compactor
        .compact(&history, &provider(), "model", &mut cx)
        .await
        .unwrap()
        .unwrap();
    assert!(is_checkpoint(&replaced[0]));
    assert!(replaced.ends_with(&history[5..]));
    assert!(cx.seen.len() > 1, "the fallback uses the chunked engine");
    for request in cx.seen {
        assert!(request.system.starts_with(CHECKPOINT_PROMPT));
        assert!(request.system.contains("under 6000 characters"));
        assert!(request.output.json_schema.is_some());
        assert!(serde_json::to_vec(&request.items).unwrap().len() <= SUMMARY_BYTES);
    }
}

#[tokio::test]
async fn managed_dispatch_uses_the_matching_overrides_engine_and_output_policy() {
    let compactor = managed(
        r#"{"strategies":{"chunked":{"chars":4800}}, "overrides":[
        {"provider":{"type":"anthropic"},"model":"matched","strategy":"chunked",
         "strategies":{"chunked":{"structured_output":true}}}] }"#,
    );
    let (history, mut cx) = fixture();
    let replaced = compactor
        .compact(&history, &provider(), "model", &mut cx)
        .await
        .unwrap()
        .unwrap();
    assert!(is_checkpoint(&replaced[0]));
    assert_eq!(cx.seen.len(), 1);
    assert_eq!(cx.seen[0].system, cx.conversation.system);
    assert!(cx.seen[0].output.json_schema.is_none());
    cx.seen.clear();
    cx.reply = vec![Item::assistant(r#"{"summary":"override checkpoint"}"#)];
    let replaced = compactor
        .compact(&history, &provider(), "matched", &mut cx)
        .await
        .unwrap()
        .unwrap();
    assert!(is_checkpoint(&replaced[0]));
    assert!(cx.seen.len() > 1);
    for request in cx.seen {
        assert!(
            request.system.contains("under 12000 characters"),
            "block replacement resets chars"
        );
        assert!(request.output.json_schema.is_some());
        assert!(serde_json::to_vec(&request.items).unwrap().len() <= SUMMARY_BYTES);
    }
}

fn ledger_in(dir: &std::path::Path) -> (Grounding, std::path::PathBuf) {
    let file = dir.join("lib.rs");
    std::fs::write(
        &file,
        format!("fn exact() {{}}\n{}", "// pad\n".repeat(100)),
    )
    .unwrap();
    let mut ledger = Grounding {
        scratchpad: Some(dir.to_path_buf()),
        ..Default::default()
    };
    ledger.touch("read", "/elsewhere/notes.md".into(), true);
    ledger.touch("edit", file.display().to_string(), true);
    ledger.touch("write", "/remote/x.rs".into(), false);
    (ledger, file)
}

#[tokio::test]
async fn each_grounding_setting_adds_only_its_own_section() {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = ledger_in(dir.path());
    let mut replaced = vec![Item::user("work")];
    replaced.extend(result("c", "error: exact message"));
    let run = |yaml: &'static str| {
        let ledger = ledger.clone();
        let replaced = replaced.clone();
        async move { ground("summary".into(), &replaced, &shaped(yaml), Some(ledger)).await }
    };

    assert_eq!(run("{}").await, "summary");

    let out = run(r#"{"checkpoint":{"file_ledger":{}}}"#).await;
    assert!(out.starts_with("summary\n\n## Files"));
    assert!(out.contains("/elsewhere/notes.md") && out.contains("/remote/x.rs"));
    assert!(!out.contains("fn exact") && !out.contains("Earlier transcript"));

    let out = run(r#"{"checkpoint":{"reattach":{"bytes":32768}}}"#).await;
    assert!(out.contains("fn exact() {}"), "the local modified file");
    assert!(!out.contains("## Files") && !out.contains("Earlier transcript"));
    assert!(
        !out.contains("/remote/x.rs"),
        "a remote file is not read here"
    );

    let out = run(r#"{"checkpoint":{"reattach":{"bytes":32768,"file_bytes":20}}}"#).await;
    assert!(out.contains("(first 20 of"), "{out}");

    let out = run(r#"{"checkpoint":{"transcript":{}}}"#).await;
    assert!(!out.contains("## Files") && !out.contains("fn exact"));
    let path = out
        .split("is in ")
        .nth(1)
        .unwrap()
        .split(". For exact")
        .next()
        .unwrap();
    assert!(path.starts_with(dir.path().to_str().unwrap()));
    assert!(
        std::fs::read_to_string(path)
            .unwrap()
            .contains("error: exact message")
    );

    // Without a session there is nothing to ground in.
    assert_eq!(
        ground(
            "summary".into(),
            &replaced,
            &shaped(r#"{"checkpoint":{"file_ledger":{}}}"#),
            None
        )
        .await,
        "summary"
    );
}
