//! The `agents` tool: one per agent, knowing whose it is.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bruh_core::diagnostics::model_error;
use bruh_core::provider::ProviderId;
use bruh_core::tool::{Async, Concurrency, Tool, ToolCtx, ToolDef, ToolOut};
use serde::Deserialize;

use crate::{Agents, Create, Entry, Life, ROOT, Sent, State};

pub struct AgentsTool {
    agents: Agents,
    me: String,
    /// A child's tool acts only while that agent is live: not after it is
    /// deleted, nor in a replacement tree, even if its name is reused.
    life: Option<Life>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    action: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    provider: Option<ProviderId>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    computer: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
}

impl AgentsTool {
    pub(crate) fn new(agents: Agents, me: &str, life: Option<Life>) -> Self {
        AgentsTool {
            agents,
            me: me.to_string(),
            life,
        }
    }

    pub(crate) fn life(&self) -> Option<Life> {
        self.life
    }

    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "agents".into(),
            description: "Run other agents alongside you. An agent is a separate model with its own \
                conversation, tools and context window; it keeps its conversation between messages, \
                so send follow-ups to an agent that already knows the work rather than creating a \
                new one. create: start one (`name`, optional `task`, `model`, `provider`, `effort`, \
                `computer`, `cwd`; it gets all your tools unless `tools` restricts it). send: message an agent (`to`, `message`). \
                Sent to an agent you created (or one below it), the message is a request: its \
                answer arrives in your inbox. create and send return immediately with a queued \
                acknowledgement. Continue other work or end your turn; a reply wakes you when it \
                arrives. Requests from one requester with the same outcome are grouped, headed \
                `[reply from NAME to #N]` with their request numbers. A reply is a result, not a \
                new request. When a descendant reply resumes your turn without other requesters, \
                your synthesis goes to your creator. Ending while waiting on a task can hold owed \
                answers and uphill results until the wait ends. \
                Sent to anyone else (your creator, a sibling, root) it is a note that is queued \
                and expects no reply. list: every agent and what it is doing. models: the providers and \
                models an agent can run on, with context windows and effort levels (`provider` \
                narrows it); look before choosing another model. stop: cancel an agent's turn \
                or settle its idle held replies; it keeps its conversation and independent tasks. delete: remove an agent and the agents \
                it created. Delegate work that is separable and benefits from a fresh context — \
                exploring, reviewing, researching — not the step you need next; agents share \
                the files you edit."
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["create", "send", "list", "models", "stop", "delete"]
                    },
                    "name": {
                        "type": "string",
                        "description": "For create, stop and delete: the agent. Lowercase letters, digits, - and _."
                    },
                    "task": {
                        "type": "string",
                        "description": "For create: its first request, answered like a send."
                    },
                    "to": { "type": "string", "description": "For send: the agent to message." },
                    "message": { "type": "string", "description": "For send." },
                    "provider": provider_schema("For create; default yours. For models: list only this provider instance's."),
                    "model": { "type": "string", "description": "For create; default yours, or the provider's default when the provider differs. `models` lists them. A smaller model suits exploration." },
                    "effort": { "type": "string", "description": "For create." },
                    "computer": { "type": "string", "description": "For create: pin its execution target; default inherit yours." },
                    "cwd": { "type": "string", "description": "For create: directory on its computer, relative to yours on the same target, otherwise the target's working directory." },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For create, optional: leave it out and the agent gets all of your tools. Give it only to deliberately restrict the agent to a subset of yours, by exact tool name, e.g. [\"bash\",\"read\"] for a reviewer. Unknown names are an error."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        }
    }

    async fn create(&self, args: Args, ctx: &ToolCtx) -> ToolOut {
        let Some(name) = args.name else {
            return ToolOut::err("create needs a `name`");
        };
        let location = match self.agents.resolve_location_as(
            &self.me,
            self.life,
            args.computer.as_deref(),
            args.cwd.as_deref().map(Path::new),
            ctx,
        ) {
            Ok(location) => location,
            Err(error) => return ToolOut::err(model_error(&error)),
        };
        let created = match self
            .agents
            .create_as(
                &self.me,
                self.life,
                Create {
                    name: name.clone(),
                    provider: args.provider,
                    model: args.model,
                    effort: args.effort,
                    cwd: location.cwd,
                    computer: location.computer,
                    tools: args.tools,
                },
            )
            .await
        {
            Ok(created) => created,
            Err(error) => return ToolOut::err(model_error(&error)),
        };
        let summary = describe_created(&created);
        let Some(task) = args.task else {
            return ToolOut::ok(format!(
                "{summary}. It is idle; send it a request with `agents send`."
            ));
        };
        self.ask(&name, &task, Some(summary))
    }

    fn ask(&self, to: &str, message: &str, preface: Option<String>) -> ToolOut {
        let sent = match self.agents.send_at(&self.me, to, message, self.life) {
            Ok(sent) => sent,
            Err(error) => return ToolOut::err(model_error(&error)),
        };
        let acknowledgement = match sent {
            Sent::Note => format!("Note queued for {to}. Notes get no reply."),
            Sent::Request { id } => {
                format!("Request #{id} queued for {to}. Its final reply will arrive in your inbox.")
            }
        };
        ToolOut::ok(match preface {
            Some(preface) => format!("{preface}. {acknowledgement}"),
            None => acknowledgement,
        })
    }
}

#[async_trait]
impl Tool for AgentsTool {
    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        let args: Args = match serde_json::from_value(args) {
            Ok(args) => args,
            Err(error) => return ToolOut::err(format!("bad arguments: {error}")),
        };
        match args.action.as_str() {
            "create" => self.create(args, ctx).await,
            "send" => {
                let (Some(to), Some(message)) = (args.to.clone(), args.message.clone()) else {
                    return ToolOut::err("send needs `to` and `message`");
                };
                if let Err(error) = self.agents.revive(&to).await {
                    return ToolOut::err(model_error(&error));
                }
                self.ask(&to, &message, None)
            }
            "list" => ToolOut::ok(list(&self.agents, &self.me)),
            "models" => match self.agents.models(&self.me, args.provider.as_ref()).await {
                Ok(text) => ToolOut::ok(text),
                Err(error) => ToolOut::err(model_error(&error)),
            },
            "stop" => {
                let Some(name) = args.name else {
                    return ToolOut::err("stop needs a `name`");
                };
                match self.agents.stop_as(Some(&self.me), self.life, &name) {
                    Ok(()) => ToolOut::ok(format!(
                        "Stopping {name}'s turn. Unread requests queued after the turn was marked Running \
                         (or after Stop if it came first) stay queued. Requests already queued \
                         at that cutoff or read by the turn receive a stopped reply with any \
                         partial work. The agent keeps its conversation and can run again."
                    )),
                    Err(error) => ToolOut::err(model_error(&error)),
                }
            }
            "delete" => {
                let Some(name) = args.name else {
                    return ToolOut::err("delete needs a `name`");
                };
                match self.agents.delete_as(Some(&self.me), self.life, &name) {
                    Ok(names) => ToolOut::ok(format!("Deleted {}.", names.join(", "))),
                    Err(error) => ToolOut::err(model_error(&error)),
                }
            }
            other => ToolOut::err(format!(
                "unknown action `{other}`; use create, send, list, stop or delete"
            )),
        }
    }
}

pub(crate) fn provider_schema(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "description": description,
        "properties": {
            "type": { "type": "string" },
            "name": { "type": "string" }
        },
        "required": ["type", "name"],
        "additionalProperties": false
    })
}

pub(crate) fn describe_created(entry: &Entry) -> String {
    let mut text = format!("Created {} ({}/{}", entry.name, entry.provider, entry.model);
    if let Some(computer) = &entry.computer {
        text.push_str(&format!(
            ", computer: {computer}, cwd: {}",
            entry.cwd.display()
        ));
    }
    if let Some(tools) = &entry.tools {
        text.push_str(&format!(", tools: {}", tools.join(", ")));
    }
    text.push(')');
    text
}

pub(crate) fn list(agents: &Agents, me: &str) -> String {
    let entries = agents.entries();
    let unopened = agents.unopened();
    let building = agents.building();
    if entries.is_empty() && unopened.is_empty() && building.is_empty() {
        return "No agents. Create one with `agents create`.".into();
    }
    let mut out = String::new();
    for name in building
        .iter()
        .filter(|name| !unopened.iter().any(|(spec, _)| spec.name == **name))
    {
        out.push_str(&format!("{name} — being created\n"));
    }
    for (spec, reason) in unopened {
        let relation = if spec.parent == me {
            " · yours".to_string()
        } else if spec.parent == ROOT {
            String::new()
        } else {
            format!(" · created by {}", spec.parent)
        };
        let state = if building.contains(&spec.name) {
            "reopening".to_string()
        } else {
            format!(
                "not reopened{}",
                reason.map_or(String::new(), |reason| format!(" ({reason})"))
            )
        };
        out.push_str(&format!(
            "{} — {state} · {}/{}{relation}",
            spec.name, spec.provider, spec.model
        ));
        if let Some(computer) = &spec.computer {
            out.push_str(&format!(" · {computer}:{}", spec.cwd.display()));
        }
        out.push_str("\n  a message retries reopening it; delete it to reuse the name\n");
    }
    for entry in entries {
        let indent = "  ".repeat(entry.depth.saturating_sub(1));
        let state = match &entry.state {
            State::Idle => "idle".to_string(),
            State::Running => "running".to_string(),
            State::Paused(why) => format!("paused ({why})"),
        };
        let relation = if entry.parent == me {
            " · yours".to_string()
        } else if entry.parent == ROOT {
            String::new()
        } else {
            format!(" · created by {}", entry.parent)
        };
        out.push_str(&format!(
            "{indent}{} — {state} · {}/{} · {} turns{relation}",
            entry.name, entry.provider, entry.model, entry.turns
        ));
        if let Some(computer) = &entry.computer {
            out.push_str(&format!(" · {computer}:{}", entry.cwd.display()));
        }
        if !entry.waiting.is_empty() {
            out.push_str(&format!(" · answering {}", entry.waiting.join(", ")));
        }
        if let Some(held) = &entry.held {
            out.push_str(&format!(" · {held}"));
        }
        if let Some(reply) = &entry.last_reply {
            let first = reply.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            let first: String = first.chars().take(100).collect();
            out.push_str(&format!("\n{indent}  last reply: {first}"));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// `path` against `cwd`, `.` and `..` by name.
pub(crate) fn resolve(cwd: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in cwd.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// A tool shared with an agent that must not elevate: an authentication
/// prompt for work the user did not start is the wrong thing to answer.
pub(crate) struct NoSudo(pub Arc<dyn Tool>);

/// Apply the same child projection to copied tools and fresh plugin bindings.
pub fn without_sudo(tool: Arc<dyn Tool>, mut def: ToolDef) -> (Arc<dyn Tool>, ToolDef) {
    if let Some(properties) = def
        .parameters
        .get_mut("properties")
        .and_then(|v| v.as_object_mut())
        && properties.remove("sudo").is_some()
    {
        if let Some(required) = def
            .parameters
            .get_mut("required")
            .and_then(|v| v.as_array_mut())
        {
            required.retain(|name| name.as_str() != Some("sudo"));
        }
        return (Arc::new(NoSudo(tool)), def);
    }
    (tool, def)
}

#[async_trait]
impl Tool for NoSudo {
    fn effect(&self) -> bruh_core::tool::Effect {
        self.0.effect()
    }
    fn plugin_namespace(&self) -> Option<&str> {
        self.0.plugin_namespace()
    }
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self(self.0.fork_for_agent(agent)?)))
    }
    fn scoped_to_computer(&self, computer: &str, cwd: &Path) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self(self.0.scoped_to_computer(computer, cwd)?)))
    }
    fn attached_computer(&self) -> Option<String> {
        self.0.attached_computer()
    }
    fn restore_attachment(&self, computer: &str) -> bool {
        self.0.restore_attachment(computer)
    }
    fn local_executor(&self) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self(self.0.local_executor()?)))
    }
    fn supports_nested(&self) -> bool {
        self.0.supports_nested()
    }
    fn process(&self) -> Option<&dyn bruh_core::process_run::Runner> {
        // Structured requests have no elevation option. Admission still gates
        // the effective command as this agent's bash before the runner sees it.
        self.0.process()
    }
    fn output_schema(&self) -> Option<serde_json::Value> {
        self.0.output_schema()
    }
    fn renderer(&self) -> Option<&dyn bruh_core::tool::ToolRenderer> {
        self.0.renderer()
    }
    fn files(&self) -> Option<&dyn bruh_core::fs_op::FileSystem> {
        self.0.files()
    }
    fn mcp_origin(&self) -> Option<(&str, &str)> {
        self.0.mcp_origin()
    }
    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        if args.get("sudo").and_then(|v| v.as_bool()) == Some(true) {
            return ToolOut::err("sudo is only available to the root agent; ask it to run this");
        }
        self.0.run(args, ctx).await
    }
}

#[cfg(test)]
#[path = "no_sudo_tests.rs"]
mod no_sudo_tests;
