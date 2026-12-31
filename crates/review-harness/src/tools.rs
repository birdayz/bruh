//! `review.plan`, `review.execute`, `review.runVerifier` and `review.post`: nested,
//! script-only operations each agent gets for itself, acting as it.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bruh_agents::{AgentTools, Caller};
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut, ToolSet};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::env::Env;
use crate::run::{self, ExecuteOptions, Executed, Input, PlanRequest, Reviewed};

/// The four operations, for [`bruh_agents::Agents::add_agent_tools`].
pub struct ReviewTools {
    env: Arc<Env>,
}

impl ReviewTools {
    pub fn new(env: Env) -> Self {
        ReviewTools { env: Arc::new(env) }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Plan,
    Execute,
    RunVerifier,
    Post,
}

const KINDS: [Kind; 4] = [Kind::Plan, Kind::Execute, Kind::RunVerifier, Kind::Post];

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Plan => "review.plan",
            Kind::Execute => "review.execute",
            Kind::RunVerifier => "review.runVerifier",
            Kind::Post => "review.post",
        }
    }
}

impl AgentTools for ReviewTools {
    fn names(&self) -> Vec<String> {
        KINDS.iter().map(|k| k.name().to_string()).collect()
    }

    fn tools(&self, caller: Caller) -> ToolSet {
        let mut set = ToolSet::new();
        for kind in KINDS {
            let tool = ReviewTool {
                caller: caller.clone(),
                env: self.env.clone(),
                kind,
            };
            let def = tool.definition();
            set.push(Arc::new(tool), def);
        }
        set
    }
}

struct ReviewTool {
    caller: Caller,
    env: Arc<Env>,
    kind: Kind,
}

const PLAN_OPTIONS: &str = "{target?, intent?, previous?, lenses?, replicas?, post?}: target is pr:123, \
    mr:123, #123, !123, 123 or a PR/MR URL, <base>..<head>, worktree, or a commit (default: the current branch's \
    PR/MR, else the working tree if dirty, else HEAD); previous is an earlier report.json for a \
    delta review; lenses are repository lenses to run on the whole change; replicas 1-5 \
    reviewers per lens; post: true plans a review to post, whose reviewers re-check the PR/MR's \
    open bruh threads";

fn plan_properties() -> Value {
    json!({
        "target": { "type": "string" },
        "intent": { "type": "string", "description": "What the change claims to do, beyond its PR or commit text." },
        "previous": { "type": "string", "description": "An earlier report.json: review what changed since and re-check its open findings." },
        "lenses": { "type": "array", "items": { "type": "string" } },
        "replicas": { "type": "integer", "minimum": 1, "maximum": 5 },
        "post": { "type": "boolean", "description": "Plan a review to post: its reviewers re-check the PR's open bruh review threads." }
    })
}

impl ReviewTool {
    fn definition(&self) -> ToolDef {
        let (description, parameters) = match self.kind {
            Kind::Plan => (
                format!(
                    "Plan a code review: pin the target, pick the lenses and write each reviewer's \
                     prompt. review.plan({PLAN_OPTIONS}). Returns the plan: run_dir, every \
                     reviewer (name, lens, scope, prompt, result, agent, model) and the verifier's \
                     model, each your own by default, warnings and a digest. Change any model \
                     ({{provider: {{type, name}}, model, effort}}, from models.list), then review.execute(plan)."
                ),
                json!({
                    "type": "object",
                    "properties": plan_properties(),
                    "additionalProperties": false
                }),
            ),
            Kind::Execute => (
                format!(
                    "Run a code review: review.execute(plan or {PLAN_OPTIONS}, {{verify?, post?}}). \
                     Starts one agent per reviewer on its model and awaits them all, sends an \
                     invalid result back once, then merges, runs the verifier, decides ACK or NAK \
                     and renders report.md; with post: true it re-checks the PR's open bruh threads, \
                     shows its progress in the PR's one summary comment, sets the bruh/review \
                     commit status, resolves fixed threads and posts a review of new findings \
                     only. On GitHub a rate-limited status is only a warning in log and \
                     leaves the commit's earlier one: go by the verdict. Deletes its agents. Returns {{run, verdict, report_md, report}} \
                     (plus summary_url, review_url and log when posted); with verify: false the reviewer results, for review.runVerifier. \
                     Refuses a plan whose lenses, scopes or prompts changed. Takes minutes: run \
                     the script with background: true."
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "input": { "type": "object", "description": "A plan from review.plan, or plan options." },
                        "options": {
                            "type": "object",
                            "properties": {
                                "verify": { "type": "boolean" },
                                "post": { "type": "boolean" }
                            },
                            "additionalProperties": false
                        }
                    },
                    "required": ["input"],
                    "additionalProperties": false
                }),
            ),
            Kind::RunVerifier => (
                "Verify and decide reviews run with review.execute(…, {verify: false}): \
                 review.runVerifier(...results) merges their results (several plans or replicas \
                 of one target), runs the verifier, decides ACK or NAK and renders report.md. \
                 Returns {run, verdict, report_md, report}."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "results": { "type": "array", "items": { "type": "object" }, "minItems": 1 }
                    },
                    "required": ["results"],
                    "additionalProperties": false
                }),
            ),
            Kind::Post => (
                "Post a decided review to its pull request: review.post(result), result being what \
                 review.execute or review.runVerifier returned. Writes the PR's summary comment, \
                 sets the bruh/review commit status, resolves fixed bruh threads with \
                 'Fixed in <sha>.' and posts a review only of new inline findings; refuses if \
                 the PR moved past the reviewed commit. On GitHub a rate-limited status is \
                 only a warning in log and leaves the commit's earlier one: go by the verdict. \
                 Returns {review_url, summary_url, log}."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": { "run": { "type": "string" } },
                    "required": ["run"]
                }),
            ),
        };
        ToolDef {
            name: self.kind.name().into(),
            description,
            parameters,
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        }
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> Result<Value, String> {
        let env = &self.env;
        match self.kind {
            Kind::Plan => {
                let request: PlanRequest =
                    serde_json::from_value(args).map_err(|e| format!("bad plan options: {e}"))?;
                let plan = run::plan(&self.caller, &ctx.cwd, request, env)
                    .await
                    .map_err(|e| e.to_string())?;
                json(&plan)
            }
            Kind::Execute => {
                #[derive(Deserialize)]
                struct Args {
                    input: Value,
                    #[serde(default)]
                    options: ExecuteOptions,
                }
                let args: Args =
                    serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
                let input = Input::from_json(args.input).map_err(|e| e.to_string())?;
                let executed = run::execute(&self.caller, &ctx.cwd, input, args.options, env)
                    .await
                    .map_err(|e| e.to_string())?;
                if let Executed::Decided(decided) = &executed
                    && let Some(error) = &decided.post_error
                {
                    return Err(format!(
                        "the review is {} ({}), but posting it failed: {error}",
                        decided.verdict,
                        PathBuf::from(&decided.run).join("report.md").display()
                    ));
                }
                json(&executed)
            }
            Kind::RunVerifier => {
                #[derive(Deserialize)]
                struct Args {
                    results: Vec<Reviewed>,
                }
                let args: Args = serde_json::from_value(args).map_err(|e| {
                    format!(
                        "bad arguments: give results of review.execute(…, {{verify: false}}): {e}"
                    )
                })?;
                let decided = run::run_verifier(&self.caller, args.results, env)
                    .await
                    .map_err(|e| e.to_string())?;
                json(&decided)
            }
            Kind::Post => {
                let run = args["run"]
                    .as_str()
                    .ok_or("give a review result with its run")?;
                let posted = run::post(&PathBuf::from(run), env)
                    .await
                    .map_err(|e| e.to_string())?;
                json(&posted)
            }
        }
    }
}

fn json<T: serde::Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

#[async_trait]
impl Tool for ReviewTool {
    fn output_schema(&self) -> Option<Value> {
        Some(json!({ "type": "object" }))
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        match self.call(args, ctx).await {
            Ok(value) => ToolOut::Done(Done::json(value)),
            Err(error) => ToolOut::err(error),
        }
    }
}
