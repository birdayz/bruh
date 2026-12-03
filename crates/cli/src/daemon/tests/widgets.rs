//! The real TypeScript coordinator posts a widget without returning its result.
use super::*;
use bruh_core::{Item, mock::Mock, tool::ToolPresentation};
use serde_json::{Value, json};

#[tokio::test]
async fn nested_widget_render_keeps_a_small_durable_reference_without_a_script_return() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("widget.html"),
        "<h1>Reusable widget</h1>",
    )
    .unwrap();
    let root = directory.path().join("web-widgets");
    let widgets = Arc::new(bruh_web::Widgets::new(root.clone()));
    let script = Arc::new(bruh_script::TypeScriptTool::default());
    let tools = bruh_core::Registry::new();
    tools
        .register(widgets.clone(), widgets.definition())
        .unwrap();
    tools.register(script.clone(), script.definition()).unwrap();
    let source = r#"
        const saved = await tools.call('widgets', {action:'publish', path:'widget.html', title:'Reusable view'});
        await tools.call('widgets', {action:'render', id:saved.id, data:{rows:'x'.repeat(250000), count:7}});
    "#;
    let provider = Mock::new(serde_json::from_value(json!({"steps":[
        {"calls":[{"id":"post-widget","name":"script","args":json!({"source":source}).to_string()}]},
        {"text":"Posted."}
    ]})).unwrap());
    let mut agent = Agent::new(
        Arc::new(provider),
        tools,
        ToolCtx {
            cwd: directory.path().into(),
        },
    );
    let (tx, _rx) = bruh_core::event::channel();
    agent.run("Show the widget.", &tx).await.unwrap();
    for replay in [false, true] {
        if replay {
            agent.resume(agent.records().to_vec()).unwrap();
        }
        let code = agent
            .items()
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id,
                    is_error: false,
                    presentation: Some(ToolPresentation::CodeExecution(code)),
                    ..
                } if id == "post-widget" => Some(code),
                _ => None,
            })
            .expect("script presentation must survive replay");
        assert!(code.error.is_none(), "{:?}", code.error);
        let reference = code
            .calls
            .iter()
            .filter(|call| call.name == "widgets" && !call.is_error)
            .filter_map(|call| serde_json::from_str::<Value>(&call.result).ok())
            .find(|value| value["kind"] == "widget")
            .expect("successful nested render was not recorded");
        assert!(reference.to_string().len() < 4096);
        assert!(reference.get("data").is_none());
        assert!(
            code.value.as_ref().is_none_or(Value::is_null),
            "display must not depend on a returned widget"
        );
        let instance = reference["instance"].as_str().unwrap();
        let saved: Value = serde_json::from_slice(
            &std::fs::read(root.join("instances").join(format!("{instance}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["id"], reference["id"]);
        assert_eq!(saved["data"]["count"], 7);
        assert_eq!(saved["data"]["rows"].as_str().unwrap().len(), 250000);
    }
    agent.tasks().shutdown(bruh_core::process::GRACE).await;
}
