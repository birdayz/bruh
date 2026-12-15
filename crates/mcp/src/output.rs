//! Keep an oversized MCP result out of the context window without losing it.
//!
//! Every published MCP tool is wrapped, whichever connector built it. The
//! limit is shared with the reconciler, so a config change applies to the
//! next call without reconnecting any server.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bruh_core::tool::{Done, ToolRenderer};
use bruh_core::{Tool, ToolCtx, ToolOut};

pub(crate) struct Capped {
    pub(crate) name: String,
    pub(crate) origin: Option<(String, String)>,
    pub(crate) inner: Arc<dyn Tool>,
    pub(crate) limit: Arc<AtomicUsize>,
}

/// The largest structured value code keeps when the model-facing text is cut:
/// the script interpreter's default bound on one host payload.
const VALUE_BYTES: usize = 1024 * 1024;

#[async_trait]
impl Tool for Capped {
    fn effect(&self) -> bruh_core::tool::Effect {
        self.inner.effect()
    }

    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            name: self.name.clone(),
            origin: self.origin.clone(),
            inner: self.inner.fork_for_agent(agent)?,
            limit: self.limit.clone(),
        }))
    }

    fn mcp_origin(&self) -> Option<(&str, &str)> {
        self.origin
            .as_ref()
            .map(|(server, tool)| (server.as_str(), tool.as_str()))
            .or_else(|| self.inner.mcp_origin())
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }

    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        self.inner.renderer()
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        let declared = self.inner.output_schema().is_some();
        match self.inner.run(args, ctx).await {
            ToolOut::Done(done) => ToolOut::Done(self.cap(done, declared).await),
            ToolOut::Deferred(pending) => {
                let (name, limit) = (self.name.clone(), Arc::clone(&self.limit));
                ToolOut::Deferred(pending.map(move |done| cap_done(name, limit, declared, done)))
            }
        }
    }
}

impl Capped {
    async fn cap(&self, done: Done, declared: bool) -> Done {
        cap_done(self.name.clone(), Arc::clone(&self.limit), declared, done).await
    }
}

/// The cap bounds what the model is sent, not what code receives: a
/// structured value survives as the explicit value (`docs/specs/tools.md#results`).
async fn cap_done(name: String, limit: Arc<AtomicUsize>, declared: bool, mut done: Done) -> Done {
    let max = limit.load(Ordering::Acquire);
    if done.text.len() <= max {
        return done;
    }
    if let Ok(value) = done.code_value(declared)
        && (value.is_object() || value.is_array())
        && value.to_string().len() <= VALUE_BYTES
    {
        done = done.with_value(value);
    }
    // A cut JSON body is no longer JSON: it is a head and a notice.
    done.output_kind = bruh_core::tool::OutputKind::Text;
    // Writing the file is blocking I/O, and the text may be megabytes.
    let text = std::mem::take(&mut done.text);
    done.text = tokio::task::spawn_blocking(move || cap(text, &name, max, &std::env::temp_dir()))
        .await
        .unwrap_or_else(|_| "[MCP output was too large and could not be truncated]".into());
    done
}

/// The model gets the head, cut on a character boundary, and a path to the
/// whole text. The file is `bruh-mcp-<tool>-*.txt`, readable by its owner only:
/// MCP output may hold anything the server could read.
pub(crate) fn cap(text: String, tool: &str, max: usize, dir: &Path) -> String {
    bruh_core::tools::spill::Spill::mcp(tool).cap(text, max, dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::item::Image;

    fn saved_path(text: &str) -> &Path {
        Path::new(
            text.split("saved to ")
                .nth(1)
                .expect("a saved path")
                .trim_end_matches(']'),
        )
    }

    #[test]
    fn short_results_are_not_capped_or_saved() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(cap("small".into(), "t", 10, dir.path()), "small");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn oversized_results_keep_the_head_and_save_the_whole_text() {
        let dir = tempfile::tempdir().unwrap();
        // A multi-byte character straddles the cut point.
        let full = format!("abcd{}", "é".repeat(20));
        let shown = cap(full.clone(), "grafana/query loki", 5, dir.path());
        assert!(
            shown.starts_with("abcd\n\n[truncated: 4 of 44 bytes shown; full output saved to "),
            "{shown}"
        );
        let path = saved_path(&shown);
        assert_eq!(path.parent().unwrap(), dir.path());
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("bruh-mcp-grafana_query_loki-") && name.ends_with(".txt"),
            "{name}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), full);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn an_unwritable_directory_still_truncates_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let shown = cap("x".repeat(100), "t", 10, &dir.path().join("absent"));
        let expected = format!(
            "{}\n\n[truncated: 10 of 100 bytes shown; full output could not be saved:",
            "x".repeat(10)
        );
        assert!(shown.starts_with(&expected), "{shown}");
    }

    struct Big;
    #[async_trait]
    impl Tool for Big {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            let mut done = Done::err("y".repeat(50)).with_images(vec![Image {
                media_type: "image/png".into(),
                data: "AA==".into(),
            }]);
            done.is_error = true;
            ToolOut::Done(done)
        }
    }

    #[tokio::test]
    async fn capped_forks_keep_the_live_limit_and_spill_name() {
        /// Counts its calls, and keeps the names it was forked for.
        struct Counter(AtomicUsize, Arc<std::sync::Mutex<Vec<String>>>);
        #[async_trait]
        impl Tool for Counter {
            fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
                self.1.lock().unwrap().push(agent.to_string());
                Some(Arc::new(Self(AtomicUsize::new(0), self.1.clone())))
            }
            async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
                ToolOut::ok(format!("{}-payload", self.0.fetch_add(1, Ordering::SeqCst)))
            }
        }
        let limit = Arc::new(AtomicUsize::new(100));
        let forked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool = Capped {
            name: "demo.scoped".into(),
            origin: None,
            inner: Arc::new(Counter(AtomicUsize::new(0), forked.clone())),
            limit: limit.clone(),
        };
        let child = tool.fork_for_agent("child").expect("cap forwards forks");
        assert_eq!(*forked.lock().unwrap(), ["child"], "the name is passed on");
        let ctx = ToolCtx { cwd: "/tmp".into() };
        for executor in [&tool as &dyn Tool, child.as_ref()] {
            let ToolOut::Done(done) = executor.run(serde_json::json!({}), &ctx).await else {
                panic!("counter is immediate");
            };
            assert_eq!(done.text, "0-payload");
        }
        limit.store(2, Ordering::Release);
        let ToolOut::Done(done) = child.run(serde_json::json!({}), &ctx).await else {
            panic!("counter is immediate");
        };
        assert!(
            done.text.starts_with("1-\n\n[truncated: 2 of "),
            "{}",
            done.text
        );
        let path = saved_path(&done.text);
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("bruh-mcp-demo.scoped-")
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "1-payload");
        std::fs::remove_file(path).unwrap();
        let shared = Capped {
            name: "demo.shared".into(),
            origin: None,
            inner: Arc::new(Big),
            limit,
        };
        assert!(shared.fork_for_agent("child").is_none());
    }

    struct ForegroundBig;
    #[async_trait]
    impl Tool for ForegroundBig {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            ToolOut::foreground(async {
                Done::err("y".repeat(50)).with_images(vec![Image {
                    media_type: "image/png".into(),
                    data: "AA==".into(),
                }])
            })
        }
    }

    #[tokio::test]
    async fn owned_work_is_capped_at_completion_without_losing_its_result_fields() {
        let limit = Arc::new(AtomicUsize::new(100));
        let tool = Capped {
            name: "demo.foreground".into(),
            origin: None,
            inner: Arc::new(ForegroundBig),
            limit: Arc::clone(&limit),
        };
        let ctx = ToolCtx { cwd: "/tmp".into() };
        let ToolOut::Deferred(work) = tool.run(serde_json::json!({}), &ctx).await else {
            panic!("wrapper must preserve owned work");
        };
        limit.store(20, Ordering::Release);
        let done = work.await;
        assert!(done.is_error);
        assert_eq!(done.images.len(), 1);
        assert!(
            done.text
                .starts_with(&format!("{}\n\n[truncated: 20 of 50", "y".repeat(20)))
        );
        let path = saved_path(&done.text).to_owned();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y".repeat(50));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn the_wrapper_reads_the_live_limit_and_keeps_flags_and_images() {
        let limit = Arc::new(AtomicUsize::new(100));
        let tool = Capped {
            name: "demo.big".into(),
            origin: None,
            inner: Arc::new(Big),
            limit: Arc::clone(&limit),
        };
        let ctx = ToolCtx { cwd: "/tmp".into() };
        let ToolOut::Done(done) = tool.run(serde_json::json!({}), &ctx).await else {
            panic!("immediate");
        };
        assert_eq!(done.text, "y".repeat(50));

        limit.store(20, Ordering::Release);
        let ToolOut::Done(done) = tool.run(serde_json::json!({}), &ctx).await else {
            panic!("immediate");
        };
        assert!(done.is_error);
        assert_eq!(done.images.len(), 1);
        assert!(
            done.text
                .starts_with(&format!("{}\n\n[truncated: 20 of 50", "y".repeat(20)))
        );
        let path = saved_path(&done.text).to_owned();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y".repeat(50));
        std::fs::remove_file(path).unwrap();
    }

    struct Structured(Done, Option<serde_json::Value>);
    #[async_trait]
    impl Tool for Structured {
        fn output_schema(&self) -> Option<serde_json::Value> {
            self.1.clone()
        }
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            ToolOut::Done(self.0.clone())
        }
    }

    #[test]
    fn the_cap_keeps_the_effect_of_the_tool_it_wraps() {
        struct Observer;
        #[async_trait]
        impl Tool for Observer {
            fn effect(&self) -> bruh_core::tool::Effect {
                bruh_core::tool::Effect::ReadOnly
            }
            async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
                ToolOut::ok("seen")
            }
        }
        let wrap = |inner: Arc<dyn Tool>| Capped {
            name: "demo.tool".into(),
            origin: None,
            inner,
            limit: Arc::new(AtomicUsize::new(10)),
        };
        assert_eq!(
            wrap(Arc::new(Observer)).effect(),
            bruh_core::tool::Effect::ReadOnly
        );
        assert_eq!(
            wrap(Arc::new(Structured(Done::ok(""), None))).effect(),
            bruh_core::tool::Effect::Effectful
        );
    }

    async fn capped(inner: Structured, limit: usize) -> Done {
        let tool = Capped {
            name: "demo.structured".into(),
            origin: None,
            inner: Arc::new(inner),
            limit: Arc::new(AtomicUsize::new(limit)),
        };
        let ToolOut::Done(done) = tool
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("immediate");
        };
        let path = saved_path(&done.text).to_owned();
        std::fs::remove_file(path).unwrap();
        done
    }

    #[tokio::test]
    async fn a_cut_body_keeps_the_structured_value_code_receives() {
        let value = serde_json::json!({"rows": (0..200).collect::<Vec<_>>()});
        let schema = serde_json::json!({"type": "object"});
        // Declared JSON, and JSON printed as text by an undeclared tool.
        for (done, declared) in [
            (Done::json(value.clone()), Some(schema)),
            (Done::ok(value.to_string()), None),
        ] {
            let done = capped(Structured(done, declared.clone()), 40).await;
            assert_eq!(done.output_kind, bruh_core::tool::OutputKind::Text);
            assert!(done.text.contains("[truncated: 40 of "), "{}", done.text);
            assert_eq!(done.code_value(declared.is_some()).unwrap(), value);
        }
        // Plain text reaches code as the model sees it.
        let text = "z".repeat(100);
        let done = capped(Structured(Done::ok(text), None), 40).await;
        assert_eq!(
            done.code_value(false).unwrap(),
            serde_json::Value::String(done.text.clone())
        );
    }

    #[tokio::test]
    async fn a_structured_value_over_the_payload_bound_reaches_code_as_the_cut_text() {
        let value = serde_json::json!({"blob": "x".repeat(VALUE_BYTES)});
        let done = capped(Structured(Done::ok(value.to_string()), None), 40).await;
        assert!(
            done.code_value(false)
                .unwrap()
                .as_str()
                .unwrap()
                .contains("[truncated: 40 of ")
        );
    }
}
