//! The session panel: per-agent sections, validated, persisted, and live.
use super::*;
use bruh_core::tool::{Exposure, Tool as _, ToolOut};
use serde_json::{Value, json};

/// `me`'s panel operation `op`, run once: its value, or its error.
async fn panel(s: &Session, me: &str, op: &str, args: Value) -> Result<Value, String> {
    let life = s.agents.tool(me).life();
    let (tool, _) = crate::panel::operations(&s.agents, me, life)
        .into_iter()
        .find(|(_, def)| def.name == format!("panel.{op}"))
        .unwrap();
    let ctx = ToolCtx {
        cwd: s._dir.path().into(),
    };
    match tool.run(args, &ctx).await {
        ToolOut::Done(done) if done.is_error => Err(done.text),
        ToolOut::Done(done) => Ok(serde_json::from_str(&done.text).unwrap()),
        ToolOut::Deferred(_) => unreachable!("panel operations finish at once"),
    }
}

fn stats(value: &str) -> Value {
    json!({"type": "stats", "items": [{"label": "files", "value": value, "tone": "good"}]})
}

#[tokio::test]
async fn sections_belong_to_their_agent_and_setting_again_replaces() {
    let s = session(script(json!([])));
    s.agents.create(ROOT, create_request("kid")).await.unwrap();
    let mut changes = s.agents.panel_changes();
    changes.mark_unchanged();
    let receipt = panel(
        &s,
        ROOT,
        "set",
        json!({"id": "plan", "title": "Plan", "blocks": [stats("1")]}),
    )
    .await
    .unwrap();
    assert_eq!(receipt["agent"], "root");
    assert!(changes.has_changed().unwrap());
    // The same id from another agent is another section.
    panel(
        &s,
        "kid",
        "set",
        json!({"id": "plan", "title": "Kid's plan", "blocks": []}),
    )
    .await
    .unwrap();
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "plan", "title": "Plan v2", "blocks": [stats("2")],
        "badge": {"text": "on track", "tone": "good"}}),
    )
    .await
    .unwrap();
    let sections = s.agents.panel();
    assert_eq!(
        sections
            .iter()
            .map(|s| (s.agent.as_str(), s.title.as_str()))
            .collect::<Vec<_>>(),
        [("root", "Plan v2"), ("kid", "Kid's plan")]
    );
    assert_eq!(sections[0].blocks, [stats("2")]);
    let listed = panel(&s, "kid", "list", json!({})).await.unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    let only = panel(&s, "kid", "list", json!({"agent": "kid"}))
        .await
        .unwrap();
    assert_eq!(only[0]["title"], "Kid's plan");
}

#[tokio::test]
async fn patch_changes_part_of_a_section() {
    let s = session(script(json!([])));
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "t", "title": "Tests", "badge": {"text": "running"},
        "blocks": [stats("1"), {"type": "progress", "label": "suite", "value": 1, "max": 10}]}),
    )
    .await
    .unwrap();
    panel(&s, ROOT, "patch", json!({"id": "t", "badge": null,
        "block": {"index": 1, "value": {"type": "progress", "label": "suite", "value": 9, "max": 10}}}))
        .await
        .unwrap();
    let section = &s.agents.panel()[0];
    assert_eq!(section.badge, None);
    assert_eq!(section.blocks[0], stats("1"));
    assert_eq!(section.blocks[1]["value"], 9);
    let error = panel(
        &s,
        ROOT,
        "patch",
        json!({"id": "t", "block": {"index": 5, "value": stats("x")}}),
    )
    .await
    .unwrap_err();
    assert!(error.contains("block 5 does not exist"), "{error}");
    let error = panel(&s, ROOT, "patch", json!({"id": "nope", "title": "x"}))
        .await
        .unwrap_err();
    assert!(error.contains("panel.set creates it"), "{error}");
}

#[tokio::test]
async fn blocks_are_a_closed_vocabulary() {
    let s = session(script(json!([])));
    for (args, why) in [
        (
            json!({"id": "a", "title": "A", "blocks": [{"type": "html", "html": "<b>x</b>"}]}),
            "unknown block",
        ),
        (
            json!({"id": "a", "title": "A", "blocks": [{"type": "stats", "items": [{"label": "x", "value": 3}]}]}),
            "number for text",
        ),
        (
            json!({"id": "a b", "title": "A", "blocks": []}),
            "id with a space",
        ),
        (json!({"id": "a", "title": "", "blocks": []}), "empty title"),
        (
            json!({"id": "a", "title": "A", "blocks": [], "agent": "root"}),
            "unknown field",
        ),
        (
            json!({"id": "a", "title": "A", "blocks": [{"type": "progress", "label": "x", "value": 1, "max": 0}]}),
            "zero max",
        ),
    ] {
        let error = panel(&s, ROOT, "set", args).await.unwrap_err();
        assert!(error.contains("validation failed"), "{why}: {error}");
    }
    assert!(s.agents.panel().is_empty());
    let big = "x".repeat(2000);
    let blocks: Vec<Value> = (0..10)
        .map(|_| json!({"type": "text", "text": big}))
        .collect();
    let error = panel(
        &s,
        ROOT,
        "set",
        json!({"id": "a", "title": "A", "blocks": blocks}),
    )
    .await
    .unwrap_err();
    assert!(error.contains("the limit is"), "{error}");
}

#[tokio::test]
async fn only_the_root_removes_another_agents_section() {
    let s = session(script(json!([])));
    s.agents.create(ROOT, create_request("kid")).await.unwrap();
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "r", "title": "R", "blocks": []}),
    )
    .await
    .unwrap();
    panel(
        &s,
        "kid",
        "set",
        json!({"id": "k", "title": "K", "blocks": []}),
    )
    .await
    .unwrap();
    panel(
        &s,
        "kid",
        "set",
        json!({"id": "k2", "title": "K2", "blocks": []}),
    )
    .await
    .unwrap();
    let error = panel(&s, "kid", "remove", json!({"id": "r", "agent": "root"}))
        .await
        .unwrap_err();
    assert!(error.contains("only the root"), "{error}");
    assert_eq!(
        panel(&s, "kid", "remove", json!({"id": "r"}))
            .await
            .unwrap(),
        json!({"removed": false})
    );
    assert_eq!(
        panel(&s, ROOT, "remove", json!({"id": "k", "agent": "kid"}))
            .await
            .unwrap(),
        json!({"removed": true})
    );
    assert_eq!(
        panel(&s, "kid", "clear", json!({})).await.unwrap(),
        json!({"removed": 1})
    );
    assert_eq!(s.agents.panel().len(), 1);
}

#[tokio::test]
async fn an_agent_has_a_limited_number_of_sections() {
    let s = session(script(json!([])));
    for n in 0..crate::panel::MAX_SECTIONS_PER_AGENT {
        panel(
            &s,
            ROOT,
            "set",
            json!({"id": format!("s{n}"), "title": "S", "blocks": []}),
        )
        .await
        .unwrap();
    }
    let error = panel(
        &s,
        ROOT,
        "set",
        json!({"id": "one-more", "title": "S", "blocks": []}),
    )
    .await
    .unwrap_err();
    assert!(error.contains("replace or remove one"), "{error}");
    // Replacing one is still fine.
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "s0", "title": "S0", "blocks": []}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_deleted_agent_publishes_nothing_and_its_sections_stay() {
    let s = session(script(json!([])));
    s.agents.create(ROOT, create_request("kid")).await.unwrap();
    let life = s.agents.tool("kid").life();
    panel(
        &s,
        "kid",
        "set",
        json!({"id": "k", "title": "K", "blocks": []}),
    )
    .await
    .unwrap();
    s.agents.delete(Some(ROOT), "kid").unwrap();
    let (tool, _) = crate::panel::operations(&s.agents, "kid", life).remove(0);
    let ctx = ToolCtx {
        cwd: s._dir.path().into(),
    };
    let ToolOut::Done(done) = tool
        .run(json!({"id": "k", "title": "K", "blocks": []}), &ctx)
        .await
    else {
        unreachable!()
    };
    assert!(
        done.is_error && done.text.contains("was deleted"),
        "{}",
        done.text
    );
    assert_eq!(s.agents.panel().len(), 1);
}

#[tokio::test]
async fn the_panel_comes_back_with_the_session() {
    let s = session(script(json!([])));
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "plan", "title": "Plan", "blocks": [stats("58")]}),
    )
    .await
    .unwrap();
    let before = s.agents.panel();
    // Another session has its own (empty) panel ...
    s.agents.attach_root(
        s.root.inbox(),
        Some(&s._dir.path().join("sessions").join("other.jsonl")),
    );
    assert!(s.agents.panel().is_empty());
    // ... and returning to this one brings its panel back.
    s.agents.attach_root(s.root.inbox(), Some(&s.journal));
    assert_eq!(s.agents.panel(), before);
    // Without a journal it lives in memory only.
    s.agents.attach_root(s.root.inbox(), None);
    assert!(s.agents.panel().is_empty());
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "m", "title": "M", "blocks": []}),
    )
    .await
    .unwrap();
    assert_eq!(s.agents.panel().len(), 1);
}

#[tokio::test]
async fn a_child_gets_its_own_panel_operations() {
    let s = session(script(json!([])));
    let spec = Spec {
        name: "child".into(),
        parent: ROOT.into(),
        provider: ProviderId::default_instance("mock"),
        model: "mock".into(),
        effort: None,
        cwd: s._dir.path().to_path_buf(),
        computer: None,
        tools: None,
        plugin_tools: None,
        journal: None,
        deleted: false,
        created: 0,
    };
    let child = s
        .agents
        .tools_for(&spec, s.agents.new_life(), &s.agents.shared.base.snapshot())
        .unwrap();
    for name in crate::panel::NAMES {
        assert_eq!(
            child.snapshot().exposure(name),
            Some(Exposure::Nested),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_script_publishes_with_panel_and_can_describe_the_namespace() {
    let source = r#"
        const d = tools.describe('panel');
        if (!d || !d.declaration.includes('panel.patch')) throw new Error('no panel namespace: ' + JSON.stringify(d));
        return await panel.set({ id: 'demo', title: 'Demo', blocks: [{ type: 'progress', label: 'Todos', value: 111, max: 282 }] });
    "#;
    let provider = script(json!([
        { "calls": [{ "id": "p1", "name": "script", "args": json!({ "source": source }).to_string() }] },
        { "text": "published" },
    ]));
    let mut s = session(provider);
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("publish", &tx).await.unwrap();
    let out = results(&s.root);
    assert!(!out[0].1, "{out:?}");
    assert!(
        out[0].0.contains("\"agent\": \"root\"") || out[0].0.contains("\"agent\":\"root\""),
        "{out:?}"
    );
    assert_eq!(s.agents.panel()[0].title, "Demo");
}

#[tokio::test]
async fn the_receipt_says_how_much_room_the_panel_has() {
    let s = session(script(json!([])));
    let receipt = panel(
        &s,
        ROOT,
        "set",
        json!({"id": "a", "title": "A", "blocks": []}),
    )
    .await
    .unwrap();
    assert_eq!(receipt["view"], Value::Null);
    s.agents.set_panel_view(Some(crate::PanelView {
        open: true,
        width_px: 340,
    }));
    let receipt = panel(&s, ROOT, "patch", json!({"id": "a", "title": "B"}))
        .await
        .unwrap();
    assert_eq!(
        receipt["view"],
        json!({"open": true, "width_px": 340, "content_px": 284, "chars_per_line": 43})
    );
}

#[tokio::test]
async fn a_widget_block_names_a_published_widget_and_its_input() {
    let s = session(script(json!([])));
    let id = "0b6c3f6e-2a4d-4c7e-9f1a-8d2e5b7c9a10";
    panel(
        &s,
        ROOT,
        "set",
        json!({"id": "w", "title": "W", "blocks": [
        {"type": "widget", "id": id, "data": {"clusters": [{"name": "a", "on": true}]}}]}),
    )
    .await
    .unwrap();
    panel(
        &s,
        ROOT,
        "patch",
        json!({"id": "w", "block": {"index": 0,
        "value": {"type": "widget", "id": id, "data": {"clusters": []}}}}),
    )
    .await
    .unwrap();
    assert_eq!(
        s.agents.panel()[0].blocks[0]["data"],
        json!({"clusters": []})
    );
    for block in [
        json!({"type": "widget", "id": "not-a-uuid", "data": {}}),
        json!({"type": "widget", "id": id, "data": [1, 2]}),
        json!({"type": "widget", "id": id}),
    ] {
        let error = panel(
            &s,
            ROOT,
            "set",
            json!({"id": "x", "title": "X", "blocks": [block]}),
        )
        .await
        .unwrap_err();
        assert!(error.contains("validation failed"), "{error}");
    }
}
