//! Reproduction (finding 4): `tools.read_max_bytes` is one process-wide atomic
//! (crates/core/src/tools/read.rs:18-27) that *any* registry's `snapshot()`
//! writes (crates/core/src/tool.rs:2059-2061, 2491-2495, 2574-2578). It is not
//! part of a catalog snapshot, so it changes under another conversation's
//! step in flight and can go back to an older value.

use std::sync::Arc;

use bruh_core::managed;
use bruh_core::tool::{BuiltinSettings, ExposurePolicy, ToolSettings};
use bruh_core::{Registry, Tool, ToolCtx, ToolOut};

fn settings(read_max_bytes: usize) -> ToolSettings {
    ToolSettings {
        exposure: ExposurePolicy::Source,
        read_max_bytes,
        builtins: BuiltinSettings::default(),
    }
}

async fn read_len(tool: &Arc<dyn Tool>, path: &std::path::Path) -> usize {
    let ToolOut::Done(done) = tool
        .run(
            serde_json::json!({ "path": path.to_string_lossy() }),
            &ToolCtx { cwd: "/tmp".into() },
        )
        .await
    else {
        panic!("read deferred")
    };
    assert!(!done.is_error, "{}", done.text);
    done.text.len()
}

#[tokio::test]
async fn the_read_cap_changes_under_a_pinned_step_and_can_regress() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.txt");
    std::fs::write(&file, "0123456789abcdef\n".repeat(3_000)).unwrap(); // 51,000 bytes

    // Two conversations of one process. Each has its own registry and its own
    // managed `tools` handle (crates/cli/src/daemon.rs:677-678), both built
    // from the same configuration: cap 1,000.
    let (conversation_a, conversation_b) = (Registry::new(), Registry::new());
    for registry in [&conversation_a, &conversation_b] {
        registry
            .register(Arc::new(bruh_core::tools::Read), bruh_core::tools::Read.definition())
            .unwrap();
    }
    let (policy_a, _publisher_a) = managed::channel(settings(1_000));
    let (policy_b, publisher_b) = managed::channel(settings(1_000));
    conversation_a.set_exposure_policy(policy_a);
    conversation_b.set_exposure_policy(policy_b);

    // A's model step takes its snapshot; its calls resolve against it.
    let step_a = conversation_a.snapshot();
    let read_a = step_a.get("read").unwrap();
    let before = read_len(&read_a, &file).await;

    // The file changes to cap 100,000. B's section task publishes first and B
    // starts a model step. A is still inside the step it pinned above.
    publisher_b.replace(settings(100_000));
    let step_b = conversation_b.snapshot();
    let read_b = step_b.get("read").unwrap();
    let during = read_len(&read_a, &file).await;
    eprintln!("A's pinned step: read returned {before} bytes, then {during} bytes");
    assert!(before < 2_000);
    assert!(during > 50_000, "A's in-flight step took up the cap of B's snapshot");

    // A's section task has not published yet. A starts its next step with the
    // generation it has: the process-wide cap goes back to 1,000, also for B,
    // which is inside a step that had adopted 100,000.
    assert!(read_len(&read_b, &file).await > 50_000);
    let _next_step_a = conversation_a.snapshot();
    let regressed = read_len(&read_b, &file).await;
    eprintln!("B's pinned step after A's next snapshot: read returned {regressed} bytes");
    assert!(regressed < 2_000, "B's in-flight step fell back to the old cap");
}
