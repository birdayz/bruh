use super::*;
use crate::tool::{OutputKind, ToolSet};

struct Typed {
    schema: Value,
    done: Done,
    deferred: bool,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for Typed {
    fn output_schema(&self) -> Option<Value> {
        Some(self.schema.clone())
    }

    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let done = self.done.clone();
        if self.deferred {
            ToolOut::foreground(async move { done })
        } else {
            ToolOut::Done(done)
        }
    }
}

fn typed(schema: Value, done: Done, deferred: bool, calls: Arc<AtomicUsize>) -> Arc<dyn Tool> {
    Arc::new(Typed {
        schema,
        done,
        deferred,
        calls,
    })
}

/// Declared schemas describe success values only.
fn integer_or_error() -> Value {
    json!({"type":"integer"})
}

#[tokio::test]
async fn declared_values_use_pinned_contracts_for_immediate_and_deferred_results() {
    for deferred in [false, true] {
        let registry = Registry::new();
        let calls = Arc::new(AtomicUsize::new(0));
        registry
            .register(
                typed(
                    integer_or_error(),
                    Done::json(json!(42)),
                    deferred,
                    calls.clone(),
                ),
                definition("typed"),
            )
            .unwrap();
        let host = host(invocation(&registry));
        assert_eq!(host.operations()[0].output_schema, Some(integer_or_error()));
        assert_eq!(
            host.call("typed", json!({"value":1})).await.unwrap(),
            json!(42)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!host.collected.lock().unwrap().trace[0].is_error);
    }
}

#[tokio::test]
async fn a_typed_tool_failure_rejects_with_its_message() {
    let registry = Registry::new();
    registry
        .register(
            typed(
                integer_or_error(),
                Done::err("missing input").with_shell_exit(crate::tool::ShellExit::Known(
                    std::num::NonZeroU32::new(7).unwrap(),
                )),
                false,
                Arc::default(),
            ),
            definition("typed"),
        )
        .unwrap();
    let host = host(invocation(&registry));
    let error = host.call("typed", json!({"value":1})).await.unwrap_err();
    assert_eq!(error, "missing input");
    let detailed = host
        .call_with_details("typed", json!({"value":1}))
        .await
        .unwrap_err();
    assert_eq!(detailed.message, "missing input");
    assert_eq!(
        detailed.shell_exit,
        Some(crate::tool::ShellExit::Known(
            std::num::NonZeroU32::new(7).unwrap()
        ))
    );
    let trace = &host.collected.lock().unwrap().trace;
    assert!(trace[1].is_error);
    assert_eq!(trace[1].result, "missing input");
    assert!(trace[0].is_error);
    assert_eq!(trace[0].result, "missing input");
}

#[tokio::test]
async fn malformed_json_and_schema_mismatch_reject_after_effects_without_claiming_never_ran() {
    let mut malformed = Done::json(json!(null));
    malformed.text = "{broken".into();
    for done in [malformed, Done::json(json!("not an integer"))] {
        for deferred in [false, true] {
            let registry = Registry::new();
            let calls = Arc::new(AtomicUsize::new(0));
            registry
                .register(
                    typed(integer_or_error(), done.clone(), deferred, calls.clone()),
                    definition("typed"),
                )
                .unwrap();
            let invocation = invocation(&registry);
            let direct = finish(invocation.admit("typed", r#"{"value":1}"#, false).await).await;
            assert!(direct.is_error);
            assert_eq!(direct.output_kind, OutputKind::Text);
            assert!(direct.synthetic.is_none());
            assert!(direct.text.contains("invalid tool output"));
            let host = host(invocation);
            let error = host.call("typed", json!({"value":1})).await.unwrap_err();
            assert!(error.contains("invalid tool output"), "{error}");
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert!(host.collected.lock().unwrap().trace[0].is_error);
        }
    }
}

#[tokio::test]
async fn malformed_output_contract_refuses_before_execution() {
    let registry = Registry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            typed(
                json!({"type":"not-a-type"}),
                Done::json(json!(1)),
                false,
                calls.clone(),
            ),
            definition("typed"),
        )
        .unwrap();
    let host = host(invocation(&registry));
    assert!(
        host.call("typed", json!({"value":1}))
            .await
            .unwrap_err()
            .contains("invalid output contract")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn replacement_does_not_change_an_invocations_output_contract_or_executor() {
    let registry = Registry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let definitions = registry
        .register_set(ToolSet::one(
            typed(
                integer_or_error(),
                Done::json(json!(42)),
                false,
                calls.clone(),
            ),
            definition("typed"),
        ))
        .unwrap();
    let old = host(invocation(&registry));
    definitions
        .set(ToolSet::one(
            typed(
                json!({"type":"string"}),
                Done::json(json!("new")),
                false,
                calls,
            ),
            definition("typed"),
        ))
        .unwrap();
    assert_eq!(
        old.call("typed", json!({"value":1})).await.unwrap(),
        json!(42)
    );
    assert_eq!(old.operations()[0].output_schema, Some(integer_or_error()));
    assert_eq!(
        host(invocation(&registry))
            .call("typed", json!({"value":1}))
            .await
            .unwrap(),
        json!("new")
    );
}

#[tokio::test]
async fn undeclared_json_text_reaches_code_parsed_but_history_keeps_the_text() {
    struct Text;
    #[async_trait]
    impl Tool for Text {
        async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
            ToolOut::ok(match args["value"].as_i64() {
                Some(0) => "null",
                Some(1) => "{}",
                Some(2) => r#"{"holidays":[{"name":"Herbstferien"}]}"#,
                _ => "",
            })
        }
    }
    let registry = Registry::new();
    registry
        .register(Arc::new(Text), definition("text"))
        .unwrap();
    let invocation = invocation(&registry);
    let host = host(invocation.clone());
    for (value, expected) in [
        (0, json!("null")),
        (1, json!({})),
        (2, json!({"holidays":[{"name":"Herbstferien"}]})),
        (3, Value::Null),
    ] {
        assert_eq!(
            host.call("text", json!({"value":value})).await.unwrap(),
            expected
        );
    }
    // The durable body is never re-encoded by the guess.
    let done = finish(invocation.admit("text", r#"{"value":2}"#, false).await).await;
    assert_eq!(done.output_kind, OutputKind::Text);
    assert_eq!(done.text, r#"{"holidays":[{"name":"Herbstferien"}]}"#);
}

#[tokio::test]
async fn raw_read_value_is_exact_and_a_missing_file_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.txt");
    let source = "\u{feff}[computer: local]\r\nlast";
    std::fs::write(&path, source).unwrap();
    let registry = crate::tools::builtin();
    let host = host(invocation(&registry));
    let result = host.call("read", json!({"path":path})).await.unwrap();
    assert_eq!(result["text"], source);
    assert!(result.get("is_error").is_none());
    assert_eq!(result["read"]["truncated"], false);
    assert_eq!(result["read"]["end_byte"], source.len());
    let error = host
        .call("read", json!({"path":dir.path().join("missing.txt")}))
        .await
        .unwrap_err();
    assert!(error.contains("missing.txt"), "{error}");
}

#[tokio::test]
async fn nested_diagnostics_and_resolved_target_survive_coordination() {
    struct NotesProgram;
    #[async_trait]
    impl Coordinator for NotesProgram {
        async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
            host.call("typed", json!({"value": 1})).await
        }
    }
    #[async_trait]
    impl Tool for NotesProgram {
        fn coordinator(&self) -> Option<&dyn Coordinator> {
            Some(self)
        }
        async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
            panic!("host bypass")
        }
    }
    let registry = Registry::new();
    let mut value = Done::json(json!(42));
    value.metadata.computer = Some("remote".into());
    value.metadata.notes.push("input warning".into());
    registry
        .register(
            typed(integer_or_error(), value, false, Arc::default()),
            definition("typed"),
        )
        .unwrap();
    registry
        .register(Arc::new(NotesProgram), definition("program"))
        .unwrap();
    let done = finish(
        invocation(&registry)
            .admit("program", r#"{"value":1}"#, false)
            .await,
    )
    .await;
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(done.metadata.notes, ["input warning"]);
    assert_eq!(
        done.execution_trace()[0].computer.as_deref(),
        Some("remote")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&done.text).unwrap()["result"],
        42
    );
}

#[tokio::test]
async fn invalid_extension_contract_refuses_before_host_effects() {
    struct Extension(Arc<AtomicUsize>);
    #[async_trait]
    impl Host for Extension {
        fn operations(&self) -> Vec<Operation> {
            vec![Operation {
                name: "host.invalid".into(),
                description: "test".into(),
                input_schema: json!({"type":"object"}),
                output_schema: Some(json!({"type":"not-a-type"})),
                mcp: None,
            }]
        }
        async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!(42))
        }
    }
    let registry = Registry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut invocation = invocation(&registry);
    let extension: Arc<dyn Host> = Arc::new(Extension(calls.clone()));
    invocation.extension_operations = extension.operations();
    invocation.extension = Some(extension);
    assert!(
        host(invocation)
            .call("host.invalid", json!({}))
            .await
            .unwrap_err()
            .contains("invalid output contract")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
