use super::*;
use crate::event::{self, Event};
use crate::item::{Item, Opaque, Role, Usage};
use crate::provider::quota::{QuotaMeasure, QuotaMeter, QuotaSnapshot};
use crate::provider::{JsonSchema, Providers, ToolChoice, ToolSpec};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, PartialEq)]
struct RequestSnapshot {
    conversation_id: Option<String>,
    model: String,
    effort: Option<String>,
    system: String,
    items: Vec<Item>,
    tools: Vec<(String, String, serde_json::Value)>,
    output: OutputOptions,
    items_address: usize,
    tools_address: usize,
}

impl From<Request<'_>> for RequestSnapshot {
    fn from(req: Request<'_>) -> Self {
        Self {
            conversation_id: req.conversation_id.map(str::to_owned),
            model: req.model.to_owned(),
            effort: req.effort.map(str::to_owned),
            system: req.system.to_owned(),
            items: req.items.to_vec(),
            tools: req
                .tools
                .iter()
                .map(|tool| {
                    (
                        tool.name.clone(),
                        tool.description.clone(),
                        tool.parameters.clone(),
                    )
                })
                .collect(),
            output: req.output,
            items_address: req.items.as_ptr() as usize,
            tools_address: req.tools.as_ptr() as usize,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Models,
    DisplayName(String),
    Unavailable,
    Window(String),
    Limits(String),
    Effort(String),
    Ready,
    SchemaSupport,
    Validate(OutputOptions),
    Quota(QuotaRefresh),
    Retryable,
    RetryAt,
    RetryFallback,
    Stream(bool, RequestSnapshot),
}

#[derive(Debug, PartialEq, Eq)]
struct LeafError(&'static str);

impl std::fmt::Display for LeafError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for LeafError {}

struct Probe {
    model: &'static str,
    report: QuotaReport,
    calls: Mutex<Vec<Call>>,
    replayed: Mutex<Vec<Vec<serde_json::Value>>>,
    ready_error: AtomicBool,
    primary_error: AtomicBool,
    deadline: tokio::time::Instant,
}

impl Probe {
    fn new(model: &'static str, used: f64) -> Self {
        let mut meter = QuotaMeter::unknown();
        meter.measure = QuotaMeasure::UsedFraction(used);
        // Deliberately denied: observing quota must never gate sampling.
        meter.allowed = Some(false);
        meter.limit_reached = Some(true);
        Self {
            model,
            report: QuotaReport::ready(
                QuotaSnapshot {
                    observed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(123),
                    meters: vec![meter],
                },
                Duration::from_secs(7),
                Duration::from_secs(53),
            ),
            calls: Mutex::new(Vec::new()),
            replayed: Mutex::new(Vec::new()),
            ready_error: AtomicBool::new(false),
            primary_error: AtomicBool::new(false),
            deadline: tokio::time::Instant::now() + Duration::from_secs(17),
        }
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn is_transient(error: &anyhow::Error) -> bool {
        error.downcast_ref::<LeafError>() == Some(&LeafError("retry"))
    }

    fn respond(&self, req: Request<'_>, tx: &EventTx, fallback: bool) -> anyhow::Result<Response> {
        self.record(Call::Stream(fallback, req.clone().into()));
        self.replayed.lock().unwrap().push(
            req.items
                .iter()
                .filter_map(|item| item.own_opaque(self.kind(), req.model).cloned())
                .collect(),
        );
        if !fallback && self.primary_error.load(Ordering::SeqCst) {
            let _ = tx.send(Event::ReasoningDelta("partial leaf reasoning".into()));
            return Err(anyhow::Error::new(LeafError("retry")).context("leaf transport"));
        }
        let _ = tx.send(Event::TextDelta(self.model.into()));
        Ok(Response {
            items: leaf_items(self.kind(), req.model),
            usage: usage(),
            ttft: Some(Duration::from_millis(23)),
        })
    }
}

#[async_trait]
impl Provider for Probe {
    fn name(&self) -> &str {
        "raw-leaf"
    }

    fn kind(&self) -> &str {
        "wire-family"
    }

    fn default_model(&self) -> &str {
        self.model
    }

    async fn quota(&self, refresh: QuotaRefresh) -> QuotaReport {
        self.record(Call::Quota(refresh));
        self.report.clone()
    }

    async fn models(&self) -> Vec<String> {
        self.record(Call::Models);
        vec![self.model.into(), format!("{}-alias", self.model)]
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.record(Call::DisplayName(model.into()));
        Some(format!("label for {model}"))
    }

    async fn unavailable_models(&self) -> Vec<UnavailableModel> {
        self.record(Call::Unavailable);
        vec![UnavailableModel {
            name: "unavailable model".into(),
            reason: "account does not offer it".into(),
        }]
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        self.record(Call::Window(model.into()));
        Some(123_456)
    }

    async fn request_limits(&self, model: &str) -> RequestLimits {
        self.record(Call::Limits(model.into()));
        limits()
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        self.record(Call::Effort(model.into()));
        efforts()
    }

    fn ready(&self) -> anyhow::Result<()> {
        self.record(Call::Ready);
        if self.ready_error.load(Ordering::SeqCst) {
            return Err(LeafError("ready").into());
        }
        Ok(())
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        self.record(Call::Retryable);
        Self::is_transient(error)
    }

    fn retry_at(&self, error: &anyhow::Error) -> Option<tokio::time::Instant> {
        self.record(Call::RetryAt);
        Self::is_transient(error).then_some(self.deadline)
    }

    fn retry_fallback(&self, error: &anyhow::Error) -> Option<&str> {
        self.record(Call::RetryFallback);
        Self::is_transient(error).then_some("leaf alternate transport")
    }

    async fn stream_fallback(&self, req: Request<'_>, tx: &EventTx) -> anyhow::Result<Response> {
        self.respond(req, tx, true)
    }

    fn supports_json_schema(&self) -> bool {
        self.record(Call::SchemaSupport);
        true
    }

    fn validate_output(&self, output: &OutputOptions) -> anyhow::Result<()> {
        self.record(Call::Validate(output.clone()));
        if output
            .json_schema
            .as_ref()
            .is_some_and(|schema| schema.name == "denied")
        {
            return Err(LeafError("output").into());
        }
        Ok(())
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> anyhow::Result<Response> {
        self.respond(req, tx, false)
    }
}

fn usage() -> Usage {
    Usage {
        input: 17,
        cached_input: 4,
        cache_write: 2,
        output: 11,
        reasoning: 3,
    }
}

fn limits() -> RequestLimits {
    RequestLimits {
        images: Some(9),
        bytes: Some(8_000_000),
        image_edge: Some(2400),
        image_bytes: Some(700_000),
    }
}

fn efforts() -> EffortOptions {
    EffortOptions {
        levels: vec!["leaf-min".into(), "leaf-max".into()],
        default: Some("leaf-max".into()),
    }
}

fn output() -> OutputOptions {
    OutputOptions {
        tool_choice: ToolChoice::None,
        json_schema: Some(JsonSchema {
            name: "leaf-schema".into(),
            schema: serde_json::json!({"type": "object", "properties": {}}),
        }),
    }
}

fn request<'a>(items: &'a [Item], tools: &'a [ToolSpec]) -> Request<'a> {
    Request {
        conversation_id: Some("opaque-routing-id"),
        model: "requested-model",
        effort: Some("leaf-max"),
        system: "the exact system\r\n",
        items,
        tools,
        output: output(),
    }
}

fn leaf_items(kind: &str, model: &str) -> Vec<Item> {
    let opaque = |carrier| {
        Some(Opaque::new(
            kind,
            model,
            serde_json::json!({"carrier": carrier, "bytes": "  raw\r\n\u{0}payload  "}),
        ))
    };
    vec![
        Item::Reasoning {
            text: "  original reasoning\r\n".into(),
            opaque: opaque("reasoning"),
        },
        Item::Message {
            role: Role::Assistant,
            text: "leaf answer\n".into(),
            origin: None,
            opaque: opaque("message"),
        },
        Item::ToolCall {
            id: "leaf-call-id".into(),
            name: "tool.name".into(),
            args: "{  \"unchanged\": true }".into(),
            opaque: opaque("call"),
        },
    ]
}

#[tokio::test]
async fn registry_keeps_named_instances_default_leaves_and_types_separate() {
    struct Other;
    #[async_trait]
    impl Provider for Other {
        fn name(&self) -> &str {
            "other-family"
        }
        fn default_model(&self) -> &str {
            "other-model"
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
            unreachable!("registry does not sample")
        }
    }

    let first: Arc<dyn Provider> = Arc::new(Instance::new(
        "account-1".into(),
        Arc::new(Probe::new("first-model", 0.25)),
    ));
    let second: Arc<dyn Provider> = Arc::new(Instance::new(
        "account-2".into(),
        Arc::new(Probe::new("second-model", 0.75)),
    ));
    let raw: Arc<dyn Provider> = Arc::new(Probe::new("default-model", 0.0));
    let other: Arc<dyn Provider> = Arc::new(Instance::new("account-1".into(), Arc::new(Other)));
    let mut registry = Providers::new();
    for provider in [&first, &second, &raw, &other] {
        registry.register(provider.clone());
    }
    let expected = [
        ProviderId::new("other-family", "account-1"),
        ProviderId::new("wire-family", "account-1"),
        ProviderId::new("wire-family", "account-2"),
        ProviderId::default_instance("wire-family"),
    ];
    assert_eq!(registry.names(), expected.iter().collect::<Vec<_>>());
    assert!(Arc::ptr_eq(registry.get(&first.id()).unwrap(), &first));
    assert!(Arc::ptr_eq(registry.get(&second.id()).unwrap(), &second));
    assert_eq!(
        registry.get(&first.id()).unwrap().models().await[0],
        "first-model"
    );
    assert_eq!(
        registry.get(&second.id()).unwrap().models().await[0],
        "second-model"
    );
    assert_eq!(raw.id(), ProviderId::default_instance("wire-family"));
    for (index, id) in expected.iter().enumerate() {
        assert_eq!(
            registry.next_after(id).unwrap().id(),
            expected[(index + 1) % expected.len()]
        );
    }
    assert!(
        registry
            .get(&ProviderId::new("wire-family", "missing"))
            .is_none()
    );
    assert!(
        registry
            .get(&ProviderId::new("other-family", "account-2"))
            .is_none()
    );
    assert!(
        registry
            .next_after(&ProviderId::new("wire-family", "missing"))
            .is_none()
    );

    let replacement: Arc<dyn Provider> = Arc::new(Instance::new(
        "account-1".into(),
        Arc::new(Probe::new("replacement", 0.5)),
    ));
    registry.register(replacement.clone());
    assert_eq!(registry.names().len(), 4);
    assert!(Arc::ptr_eq(
        registry.get(&first.id()).unwrap(),
        &replacement
    ));
    assert!(Arc::ptr_eq(registry.get(&second.id()).unwrap(), &second));
    assert!(Arc::ptr_eq(registry.get(&other.id()).unwrap(), &other));
}

#[tokio::test]
async fn catalog_limits_effort_readiness_and_custom_output_validation_delegate() {
    let leaf = Arc::new(Probe::new("account-model", 0.5));
    let instance = Instance::new("account-1".into(), leaf.clone());
    assert_eq!(instance.name(), "raw-leaf");
    assert_eq!(instance.kind(), "wire-family");
    assert_eq!(instance.id(), ProviderId::new("wire-family", "account-1"));
    assert_eq!(instance.default_model(), "account-model");
    assert_eq!(
        instance.models().await,
        ["account-model", "account-model-alias"]
    );
    assert_eq!(
        instance.model_display_name("query-model").await.as_deref(),
        Some("label for query-model")
    );
    assert_eq!(
        instance.unavailable_models().await,
        [UnavailableModel {
            name: "unavailable model".into(),
            reason: "account does not offer it".into(),
        }]
    );
    assert_eq!(instance.context_window("query-model").await, Some(123_456));
    assert_eq!(instance.request_limits("query-model").await, limits());
    assert_eq!(instance.effort_options("query-model").await, efforts());
    instance.ready().unwrap();
    leaf.ready_error.store(true, Ordering::SeqCst);
    assert_eq!(
        instance.ready().unwrap_err().downcast_ref::<LeafError>(),
        Some(&LeafError("ready"))
    );
    assert!(instance.supports_json_schema());
    instance.validate_output(&output()).unwrap();
    let mut denied = output();
    denied.json_schema.as_mut().unwrap().name = "denied".into();
    assert_eq!(
        instance
            .validate_output(&denied)
            .unwrap_err()
            .downcast_ref::<LeafError>(),
        Some(&LeafError("output"))
    );
    assert_eq!(
        *leaf.calls.lock().unwrap(),
        [
            Call::Models,
            Call::DisplayName("query-model".into()),
            Call::Unavailable,
            Call::Window("query-model".into()),
            Call::Limits("query-model".into()),
            Call::Effort("query-model".into()),
            Call::Ready,
            Call::Ready,
            Call::SchemaSupport,
            Call::Validate(output()),
            Call::Validate(denied),
        ]
    );
}

#[tokio::test]
async fn quota_is_exact_on_demand_account_local_metadata_not_sampling_policy() {
    let first = Arc::new(Probe::new("first-model", 1.0));
    let second = Arc::new(Probe::new("second-model", 0.25));
    let first_instance = Instance::new("account-1".into(), first.clone());
    let second_instance = Instance::new("account-2".into(), second.clone());
    first_instance.models().await;
    first_instance.effort_options("model").await;
    second_instance.models().await;
    assert!(
        !first
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| matches!(call, Call::Quota(_)))
    );
    assert!(
        !second
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| matches!(call, Call::Quota(_)))
    );
    assert_eq!(
        first_instance.quota(QuotaRefresh::IfStale).await,
        first.report
    );
    assert_eq!(
        second_instance.quota(QuotaRefresh::Refresh).await,
        second.report
    );
    let (tx, _rx) = event::channel();
    first_instance.stream(request(&[], &[]), &tx).await.unwrap();
    assert_eq!(
        first
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| matches!(call, Call::Quota(_)))
            .count(),
        1
    );
    assert_eq!(
        second
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| matches!(call, Call::Quota(_)))
            .count(),
        1
    );

    for report in crate::provider::quota_test_support::report_scenarios() {
        let mut leaf = Probe::new("model", 0.0);
        leaf.report = report.clone();
        let leaf = Arc::new(leaf);
        let instance = Instance::new("account".into(), leaf.clone());
        assert_eq!(instance.quota(QuotaRefresh::Refresh).await, report);
        assert_eq!(
            *leaf.calls.lock().unwrap(),
            [Call::Quota(QuotaRefresh::Refresh)]
        );
    }
}

#[tokio::test]
async fn primary_and_fallback_preserve_the_whole_request_events_response_and_typed_errors() {
    let leaf = Arc::new(Probe::new("account-model", 0.0));
    let instance = Instance::new("account".into(), leaf.clone());
    let mut items = leaf_items(leaf.kind(), "requested-model");
    items.extend(leaf_items("foreign-family", "foreign-model"));
    let tools = [ToolSpec {
        name: "tool.name".into(),
        description: "exact description\n".into(),
        parameters: serde_json::json!({"type": "object"}),
    }];
    let req = request(&items, &tools);
    let expected_request = RequestSnapshot::from(req.clone());
    let (tx, mut rx) = event::channel();
    for fallback in [false, true] {
        let response = if fallback {
            instance.stream_fallback(req.clone(), &tx).await.unwrap()
        } else {
            instance.stream(req.clone(), &tx).await.unwrap()
        };
        assert_eq!(response.items, leaf_items(leaf.kind(), req.model));
        assert_eq!(response.usage, usage());
        assert_eq!(response.ttft, Some(Duration::from_millis(23)));
        assert!(matches!(rx.try_recv(), Ok(Event::TextDelta(text)) if text == "account-model"));
        for item in response.items {
            assert_eq!(item.opaque().unwrap().provider, "wire-family");
            assert!(item.own_opaque("wire-family", req.model).is_some());
            assert!(
                item.own_opaque(&instance.id().to_string(), req.model)
                    .is_none()
            );
        }
    }
    assert_eq!(
        *leaf.calls.lock().unwrap(),
        [
            Call::Stream(false, expected_request.clone()),
            Call::Stream(true, expected_request.clone()),
        ]
    );
    assert!(rx.try_recv().is_err());
    leaf.primary_error.store(true, Ordering::SeqCst);
    let error = instance.stream(req, &tx).await.err().unwrap();
    assert_eq!(error.downcast_ref::<LeafError>(), Some(&LeafError("retry")));
    assert_eq!(
        leaf.calls.lock().unwrap().last(),
        Some(&Call::Stream(false, expected_request))
    );
}

#[tokio::test]
async fn same_kind_instances_replay_leaf_opaque_without_retagging_or_weakening_model_gate() {
    let first = Arc::new(Probe::new("first-model", 0.0));
    let second = Arc::new(Probe::new("second-model", 0.0));
    let first_instance = Instance::new("account-1".into(), first.clone());
    // Nested middleware must keep the ultimate leaf family, not the inner id.
    let second_instance = Instance::new(
        "account-2".into(),
        Arc::new(Instance::new("inner".into(), second.clone())),
    );
    assert_eq!(second_instance.name(), first_instance.name());
    assert_eq!(second_instance.kind(), first_instance.kind());
    assert_ne!(second_instance.id(), first_instance.id());
    let (tx, _rx) = event::channel();
    let minted = first_instance
        .stream(request(&[], &[]), &tx)
        .await
        .unwrap()
        .items;
    let saved = serde_json::to_vec(&minted).unwrap();
    let restored: Vec<Item> = serde_json::from_slice(&saved).unwrap();
    second_instance
        .stream(request(&restored, &[]), &tx)
        .await
        .unwrap();
    assert_eq!(serde_json::to_vec(&restored).unwrap(), saved);
    assert_eq!(
        second.replayed.lock().unwrap()[0],
        restored
            .iter()
            .map(|item| item.opaque().unwrap().value.clone())
            .collect::<Vec<_>>()
    );
    let mut other_model = request(&restored, &[]);
    other_model.model = "different-model";
    second_instance.stream(other_model, &tx).await.unwrap();
    assert!(second.replayed.lock().unwrap()[1].is_empty());
}

#[tokio::test(start_paused = true)]
async fn core_retry_keeps_leaf_classification_deadline_and_single_fallback_stage() {
    let leaf = Arc::new(Probe::new("account-model", 0.0));
    leaf.primary_error.store(true, Ordering::SeqCst);
    let instance = Instance::new("account".into(), leaf.clone());
    let transient = anyhow::Error::new(LeafError("retry")).context("outer context");
    assert!(instance.is_retryable(&transient));
    assert_eq!(instance.retry_at(&transient), Some(leaf.deadline));
    assert_eq!(
        instance.retry_fallback(&transient),
        Some("leaf alternate transport")
    );
    let permanent = anyhow::anyhow!("unrelated failure");
    assert!(!instance.is_retryable(&permanent));
    assert_eq!(instance.retry_at(&permanent), None);
    assert_eq!(instance.retry_fallback(&permanent), None);
    let req = request(&[], &[]);
    let expected_request = RequestSnapshot::from(req.clone());
    let (tx, mut rx) = event::channel();
    let response = crate::retry::RetryPolicy {
        max_retries: 1,
        initial_backoff_ms: 1,
        max_backoff_ms: 1,
    }
    .stream(&instance, req, &tx, &tx)
    .await
    .unwrap();
    assert_eq!(response.items, leaf_items("wire-family", "requested-model"));
    assert_eq!(response.usage, usage());
    assert_eq!(
        response.ttft,
        Some(Duration::from_secs(17) + Duration::from_millis(23))
    );
    let calls = leaf.calls.lock().unwrap();
    let streams: Vec<_> = calls
        .iter()
        .filter(|call| matches!(call, Call::Stream(..)))
        .cloned()
        .collect();
    assert_eq!(
        streams,
        [
            Call::Stream(false, expected_request.clone()),
            Call::Stream(false, expected_request.clone()),
            Call::Stream(true, expected_request),
        ]
    );
    assert!(!calls.iter().any(|call| matches!(call, Call::Quota(_))));
    let mut retries = 0;
    let mut fallbacks = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Retry { attempt, delay, .. } => {
                assert_eq!(attempt, 1);
                assert_eq!(delay, Duration::from_secs(17));
                retries += 1;
            }
            Event::Notice { source, message } => {
                assert_eq!(source, "provider_retry");
                assert_eq!(message, "leaf alternate transport");
                fallbacks += 1;
            }
            _ => {}
        }
    }
    assert_eq!((retries, fallbacks), (1, 1));
}
