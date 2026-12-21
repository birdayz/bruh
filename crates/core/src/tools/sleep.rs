//! Waits, and that is all.
//!
//! The test fixture for `Async::Sometimes`: it does nothing, takes as long as
//! you ask, and is cancel-safe for free because it holds no resource. It is
//! what the tests for the background path exercise. No real session is offered
//! it; see [`crate::mock::register_tools`].

use async_trait::async_trait;
use serde::Deserialize;
use std::time::Duration;

use crate::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};

/// Long enough to be useful for a demonstration, short enough that a model
/// cannot wedge a turn behind it.
const MAX_MS: u64 = 600_000;

#[derive(Deserialize)]
struct Args {
    ms: u64,
    #[serde(default)]
    background: bool,
}

pub struct Sleep;

impl Sleep {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "sleep".into(),
            description: "Wait for a number of milliseconds, then report that it \
                 waited. Does nothing else; useful for testing timing and \
                 background execution."
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "ms": {
                        "type": "integer",
                        "description": "How long to wait, in milliseconds."
                    }
                },
                "required": ["ms"],
                "additionalProperties": false
            }),
            asyncness: Async::Sometimes,
            concurrency: Concurrency::Parallel,
            doc: None,
        }
    }
}

#[async_trait]
impl Tool for Sleep {
    fn effect(&self) -> crate::tool::Effect {
        crate::tool::Effect::ReadOnly
    }

    async fn run(&self, args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };
        if args.ms > MAX_MS {
            return ToolOut::err(format!("ms must be at most {MAX_MS}"));
        }

        let ms = args.ms;
        let wait = async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Done::ok(format!("slept {ms}ms"))
        };

        if args.background {
            ToolOut::deferred(wait)
        } else {
            ToolOut::foreground(wait)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn ctx() -> ToolCtx {
        ToolCtx {
            cwd: PathBuf::from("."),
        }
    }

    #[tokio::test]
    async fn without_the_flag_it_returns_owned_foreground_work() {
        let out = Sleep.run(json!({ "ms": 10 }), &ctx()).await;
        match out {
            ToolOut::Deferred(work) => {
                assert!(matches!(
                    work.mode,
                    crate::tool::WaitMode::New {
                        background: false,
                        ..
                    }
                ));
                assert_eq!(work.await, Done::ok("slept 10ms"));
            }
            ToolOut::Done(_) => panic!("foreground work must be owned before observation"),
        }
    }

    /// The flag is authoritative: asked to background, it backgrounds, even for
    /// a wait short enough that finishing inline would have been quicker.
    #[tokio::test]
    async fn with_the_flag_it_hands_the_work_back() {
        let out = Sleep
            .run(json!({ "ms": 1, "background": true }), &ctx())
            .await;
        match out {
            ToolOut::Deferred(work) => {
                assert!(matches!(
                    work.mode,
                    crate::tool::WaitMode::New {
                        background: true,
                        ..
                    }
                ));
                assert_eq!(work.await, Done::ok("slept 1ms"));
            }
            ToolOut::Done(_) => panic!("ran inline despite background: true"),
        }
    }

    #[tokio::test]
    async fn an_absurd_duration_is_refused() {
        let out = Sleep.run(json!({ "ms": MAX_MS + 1 }), &ctx()).await;
        match out {
            ToolOut::Done(d) => assert!(d.is_error, "{}", d.text),
            ToolOut::Deferred(_) => panic!("deferred a rejected call"),
        }
    }
}
