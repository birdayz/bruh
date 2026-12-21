use super::*;
use crate::stub::{StubPolicy, Stubbed};
use crate::tool::{BuiltinSettings, ExposurePolicy, ToolSettings};

/// A tool whose every result is large.
struct Big;

#[async_trait]
impl Tool for Big {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::ok(format!("big first line\n{}", "x".repeat(3000)))
    }
}

/// A journal whose scratchpad always exists.
struct Scratch {
    journal: PathBuf,
    root: PathBuf,
}

impl SessionWriter for Scratch {
    fn path(&self) -> &Path {
        &self.journal
    }
    fn scratchpad(&self) -> Result<Option<PathBuf>> {
        Ok(Some(self.root.clone()))
    }
    fn append_records(&mut self, _records: &[SessionRecord]) -> Result<()> {
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

const POLICY: StubPolicy = StubPolicy {
    after_steps: 2,
    min_bytes: 1000,
    batch_tokens: 1000,
};

fn stubbing_agent(provider: Arc<Script>, stub: Option<StubPolicy>, root: &Path) -> Agent {
    // Stubbed results are saved only in an owner-only scratchpad.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let a = agent(provider).with_session(Box::new(Scratch {
        journal: root.join("journal.jsonl"),
        root: root.to_path_buf(),
    }));
    let big = Arc::new(Big);
    a.tools
        .register(
            big,
            ToolDef {
                name: "big".into(),
                description: "big".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let (policy, _publisher) = crate::managed::channel(ToolSettings {
        exposure: ExposurePolicy::Source,
        read_max_bytes: crate::tools::DEFAULT_READ_MAX_BYTES,
        builtins: BuiltinSettings {
            stub,
            ..BuiltinSettings::default()
        },
    });
    a.tools.set_exposure_policy(policy);
    a
}

/// Four steps, each calling `big`, then an answer.
fn four_calls() -> Arc<Script> {
    let mut steps: Vec<Vec<Item>> = (0..4)
        .map(|n| vec![call(&format!("c{n}"), "big", "{}")])
        .collect();
    steps.push(vec![Item::assistant("done")]);
    Script::new(steps)
}

fn outputs(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn stubbed(a: &Agent) -> Vec<Stubbed> {
    a.records()
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Usage(sample) => Some(sample.stubbed),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn old_large_results_reach_the_provider_as_stubs_and_history_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let provider = four_calls();
    let mut a = stubbing_agent(provider.clone(), Some(POLICY), dir.path());
    let (tx, _rx) = crate::event::channel();
    a.run("work", &tx).await.unwrap();
    assert_eq!(provider.requests(), 5);
    // Request 3: one old result (750 tokens) is not a batch yet.
    assert!(
        outputs(&provider.request(3))
            .iter()
            .all(|output| output.starts_with("big first line"))
    );
    // Request 4: results 0 and 1 have each been seen by two responses.
    let sent = outputs(&provider.request(4));
    assert_eq!(sent.len(), 4);
    for stub in &sent[..2] {
        assert!(
            stub.starts_with(
                "[older tool result omitted to save context: 3015 bytes, 2 lines, first line: \"big first line\"; full text in "
            ),
            "{stub}"
        );
        let path = stub
            .rsplit_once("full text in ")
            .unwrap()
            .1
            .trim_end_matches(']');
        assert!(Path::new(path).starts_with(dir.path().join("outputs")));
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("big first line\n{}", "x".repeat(3000))
        );
    }
    assert!(sent[2..].iter().all(|o| o.starts_with("big first line")));
    // History and the journal keep every result whole.
    assert!(
        outputs(a.items())
            .iter()
            .all(|output| output.starts_with("big first line"))
    );
    let journaled: Vec<Item> = a
        .records()
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Item(item) => Some(item.clone()),
            _ => None,
        })
        .collect();
    assert!(outputs(&journaled).iter().all(|o| o.len() == 3015));
    // Each request's usage says what it stubbed.
    let none = Stubbed::default();
    let two = Stubbed {
        results: 2,
        bytes: 6030,
    };
    assert_eq!(stubbed(&a), [none, none, none, none, two]);

    // A resumed session sends the same stubs: the choice is the history's.
    let resumed_provider = Script::new(vec![vec![Item::assistant("again")]]);
    let mut b = stubbing_agent(resumed_provider.clone(), Some(POLICY), dir.path());
    b.resume(a.records().to_vec()).unwrap();
    b.run("more", &tx).await.unwrap();
    let again = resumed_provider.request(0);
    assert_eq!(outputs(&again), sent);
}

#[tokio::test]
async fn turned_off_every_result_is_sent_whole() {
    let dir = tempfile::tempdir().unwrap();
    let provider = four_calls();
    let mut a = stubbing_agent(provider.clone(), None, dir.path());
    let (tx, _rx) = crate::event::channel();
    a.run("work", &tx).await.unwrap();
    assert!(
        outputs(&provider.request(4))
            .iter()
            .all(|output| output.starts_with("big first line"))
    );
    assert!(stubbed(&a).iter().all(Stubbed::is_empty));
    assert!(!dir.path().join("outputs").exists());
}
