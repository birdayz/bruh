//! `speech`: dictation's state for the agent (`docs/specs/speech.md`), so a
//! "why does dictation not work" turns into a look at real facts, with the
//! bundled `bruh-speech` skill saying what to do about them.

use std::sync::Arc;

use async_trait::async_trait;
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};
use serde_json::{Value, json};

pub struct SpeechTool {
    engine: Arc<bruh_speech::Engine>,
}

impl SpeechTool {
    pub fn new(engine: Arc<bruh_speech::Engine>) -> Self {
        Self { engine }
    }

    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "speech".into(),
            description: "Dictation (speech into the prompt): status reports the speech server this                 bruh sends audio to (speech.server in ~/.bruh/config.yaml), whether a key was found, a                 live check (a short silent clip transcribed), how recent dictations went with the last                 error, and this host's recorder (pw-record) and config path. For diagnosing and setting                 up dictation; the bruh-speech skill says how."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["status"]},
                    "check": {"type": "boolean", "description": "status: also send a live request to the server (default true)."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
            doc: None,
        }
    }

    async fn status(&self, check: bool) -> Value {
        let status = self.engine.status(check).await;
        let recorder = which("pw-record");
        json!({
            "status": status,
            "config": bruh_config::default_path().display().to_string(),
            "host": {
                "recorder": recorder,
                "note": "The recorder matters where a terminal records (plain bruh, bruh --attach); browsers record themselves."
            },
        })
    }
}

fn which(program: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .map(|found| found.display().to_string())
}

#[async_trait]
impl Tool for SpeechTool {
    fn effect(&self) -> bruh_core::tool::Effect {
        bruh_core::tool::Effect::ReadOnly
    }

    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        match args.get("action").and_then(Value::as_str) {
            Some("status") => {
                let check = args.get("check").and_then(Value::as_bool).unwrap_or(true);
                ToolOut::Done(Done::json(self.status(check).await))
            }
            _ => ToolOut::err("speech: the only action is status"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_without_a_server_says_it_is_not_configured() {
        let tool = SpeechTool::new(Arc::new(bruh_speech::Engine::new(Arc::new(
            bruh_speech::Settings::default,
        ))));
        let out = tool.status(true).await;
        assert_eq!(out["status"]["configured"], false);
        assert!(out["config"].as_str().unwrap().ends_with("config.yaml"));
        assert!(out["status"]["check"].is_null());
    }
}
