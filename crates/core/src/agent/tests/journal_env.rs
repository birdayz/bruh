//! Commands an agent's tools start are told that agent's journal in
//! `BRUH_SESSION`, and nothing without one (`docs/specs/core-tools.md#bash`).

use super::*;

/// A journal that keeps nothing, at a path of the test's choosing.
struct Journal(PathBuf);

impl SessionWriter for Journal {
    fn path(&self) -> &Path {
        &self.0
    }
    fn append_records(&mut self, _: &[SessionRecord]) -> Result<()> {
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

/// An agent with `bash`, elevated through `env -i` so `sudo` runs without
/// authenticating and with the environment reset, as pkexec resets it, and
/// the journal named `journal` if any.
fn agent_with(journal: Option<&Path>) -> Agent {
    let tools = crate::tools::builtin_with_elevation(Some(crate::tools::Elevation {
        program: "/usr/bin/env".into(),
        args: vec!["-i".into()],
        shell: "/bin/bash".into(),
    }));
    let agent = Agent::new(
        Script::new(vec![]),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    match journal {
        Some(path) => agent.with_session(Box::new(Journal(path.to_path_buf()))),
        None => agent,
    }
}

/// What `BRUH_SESSION` was for a command run with `extra` arguments.
async fn told(agent: &Agent, extra: serde_json::Value) -> String {
    let mut args = serde_json::json!({ "command": r#"printf %s "${BRUH_SESSION-unset}""# });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let background = args["background"] == true;
    let catalog = agent.tools.snapshot();
    let done = agent.invoke(&catalog, "bash", &args.to_string()).await;
    assert!(!done.is_error, "{}", done.text);
    if !background {
        return done.text;
    }
    let receipt: serde_json::Value = serde_json::from_str(&done.text).unwrap();
    assert_eq!(receipt["reason"], "background", "{receipt}");
    let id = agent
        .tasks
        .parse_public_id(receipt["future_id"].as_str().unwrap())
        .unwrap();
    let done = agent.tasks.wait_result(id).await;
    assert!(!done.is_error, "{}", done.text);
    done.text
}

const WAYS: [(&str, &str); 3] = [
    ("foreground", "{}"),
    ("background", r#"{"background":true}"#),
    ("elevated", r#"{"sudo":true}"#),
];

#[tokio::test]
async fn a_command_is_told_its_agents_journal_however_it_runs() {
    // A space and a quote: the elevated shell sets it from shell source.
    let journal = std::env::temp_dir().join("bruh's journal.jsonl");
    let agent = agent_with(Some(&journal));
    for (way, extra) in WAYS {
        let extra = serde_json::from_str(extra).unwrap();
        assert_eq!(
            told(&agent, extra).await,
            journal.to_str().unwrap(),
            "{way}"
        );
    }
}

#[tokio::test]
async fn a_command_of_an_agent_without_a_journal_is_told_none() {
    // Not even the journal of the bruh this one runs inside.
    if !crate::process::with_inherited_session(
        "agent::tests::journal_env::a_command_of_an_agent_without_a_journal_is_told_none",
    ) {
        return;
    }
    let agent = agent_with(None);
    for (way, extra) in WAYS {
        let extra = serde_json::from_str(extra).unwrap();
        assert_eq!(told(&agent, extra).await, "unset", "{way}");
    }
}

#[tokio::test]
async fn agents_side_by_side_are_each_told_their_own() {
    let root = std::env::temp_dir().join("root.jsonl");
    let child = std::env::temp_dir().join("agents").join("child.jsonl");
    let (root_agent, child_agent) = (agent_with(Some(&root)), agent_with(Some(&child)));
    for (way, extra) in WAYS {
        let extra: serde_json::Value = serde_json::from_str(extra).unwrap();
        let (from_root, from_child) =
            tokio::join!(told(&root_agent, extra.clone()), told(&child_agent, extra));
        assert_eq!(from_root, root.to_str().unwrap(), "{way}");
        assert_eq!(from_child, child.to_str().unwrap(), "{way}");
    }
}
