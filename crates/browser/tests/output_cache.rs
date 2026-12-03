//! Local Firefox regression for explicit/automatic element-list deduplication.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

async fn call(browser: &Browser, args: Value) -> Done {
    let ctx = ToolCtx { cwd: ".".into() };
    match browser.run(args.clone(), &ctx).await {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{args}: {}", done.text);
            done
        }
        ToolOut::Deferred(_) => panic!("browser deferred"),
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn pagination_footer_does_not_reemit_unchanged_element_lists() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("small.html");
    std::fs::write(&page, "<!doctype html><button>Unchanged control</button>").unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("file://{}",page.display()), "screenshot":false}),
    )
    .await;
    for _ in 0..2 {
        let read = call(&browser, json!({"action":"read_page"})).await;
        assert!(
            read.text.contains("button \"Unchanged control\""),
            "{}",
            read.text
        );
        assert!(
            read.text.contains("[truncated: false; next_cursor: null]"),
            "{}",
            read.text
        );
        // A screenshot is an action-list producer that does not change focus,
        // hover, or other meaningful control state on this single-button page.
        let unchanged = call(&browser, json!({"action":"screenshot", "screenshot":false})).await;
        assert!(!unchanged.text.contains("elements:"), "{}", unchanged.text);
    }
    call(&browser, json!({"action":"eval", "script":"document.querySelector('button').textContent='Changed control'"})).await;
    let changed = call(&browser, json!({"action":"screenshot", "screenshot":false})).await;
    assert!(changed.text.contains("elements:"), "{}", changed.text);
    assert!(changed.text.contains("Changed control"), "{}", changed.text);
    call(&browser, json!({"action":"close"})).await;
}
