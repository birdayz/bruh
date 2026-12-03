use super::*;
use crate::tool::OutputKind;

struct DeclaredCoordinator {
    schema: Option<Value>,
    fail: bool,
    effects: Arc<AtomicUsize>,
}

#[async_trait]
impl Coordinator for DeclaredCoordinator {
    async fn execute(&self, _: Value, _: Arc<dyn Host>) -> Result<Value, String> {
        self.effects.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            Err("coordinator failed".into())
        } else {
            Ok(json!(42))
        }
    }
}

#[async_trait]
impl Tool for DeclaredCoordinator {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    fn output_schema(&self) -> Option<Value> {
        self.schema.clone()
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        panic!("coordinator bypassed invocation host")
    }
}

fn schema() -> Value {
    json!({"anyOf":[
        {"type":"object","properties":{"result":{"type":"integer"},"error":{"type":"null"}},"required":["result","error"],"additionalProperties":false},
        {"type":"object","properties":{"text":{"type":"string"},"is_error":{"const":true}},"required":["text","is_error"],"additionalProperties":false}
    ]})
}

#[tokio::test]
async fn declared_coordinator_encodes_json_and_preserves_ordinary_error_data() {
    for fail in [false, true] {
        let registry = Registry::new();
        let effects = Arc::new(AtomicUsize::new(0));
        registry
            .register(
                Arc::new(DeclaredCoordinator {
                    schema: Some(schema()),
                    fail,
                    effects: effects.clone(),
                }),
                definition("coordinator"),
            )
            .unwrap();
        let done = finish(
            invocation(&registry)
                .admit("coordinator", r#"{"value":1}"#, false)
                .await,
        )
        .await;
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert_eq!(done.output_kind, OutputKind::Json);
        assert_eq!(done.is_error, fail);
        assert!(done.synthetic.is_none());
        assert!(done.protocol_error.is_none());
        if fail {
            assert_eq!(
                serde_json::from_str::<Value>(&done.text).unwrap(),
                json!({"result":null,"error":"coordinator failed"})
            );
            assert_eq!(done.code_value(true).unwrap_err(), done.text);
        } else {
            assert_eq!(
                done.code_value(true).unwrap(),
                json!({"result":42,"error":null})
            );
        }
    }
}

#[tokio::test]
async fn coordinator_contract_failure_does_not_claim_effects_never_ran() {
    let registry = Registry::new();
    let effects = Arc::new(AtomicUsize::new(0));
    registry
        .register(
            Arc::new(DeclaredCoordinator {
                schema: Some(json!({"type":"integer"})),
                fail: false,
                effects: effects.clone(),
            }),
            definition("coordinator"),
        )
        .unwrap();
    let done = finish(
        invocation(&registry)
            .admit("coordinator", r#"{"value":1}"#, false)
            .await,
    )
    .await;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert!(done.is_error);
    assert!(done.synthetic.is_none());
    assert!(done.protocol_error.is_some());
    assert!(done.text.contains("invalid tool output"));
}

#[tokio::test]
async fn legacy_coordinator_retains_text_envelope() {
    let registry = Registry::new();
    registry
        .register(
            Arc::new(DeclaredCoordinator {
                schema: None,
                fail: false,
                effects: Arc::default(),
            }),
            definition("coordinator"),
        )
        .unwrap();
    let done = finish(
        invocation(&registry)
            .admit("coordinator", r#"{"value":1}"#, false)
            .await,
    )
    .await;
    assert_eq!(done.output_kind, OutputKind::Text);
    // Undeclared text that is a JSON object reaches code parsed.
    assert_eq!(
        done.code_value(false).unwrap(),
        serde_json::from_str::<Value>(&done.text).unwrap()
    );
    assert_eq!(
        done.code_value(true).unwrap(),
        Value::String(done.text.clone())
    );
}
