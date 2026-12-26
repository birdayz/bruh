//! What a script's `agents.*` operations call: nested operations, one set per
//! agent.
//!
//! `agents.spawn` with a task queues it like `agents.send` and settles at once;
//! with `wait: true`, it and `agents.ask` queue their request through the
//! [`Answer`](crate::Answer) API and hand the answer to the calling execution's
//! [`Handoffs`]; the call settles at once with a handoff ticket, which the
//! script SDK observes when awaited (`docs/specs/scripting.md`, "Awaiting
//! agents"). The agents a script creates via `agents.spawn` are held by its
//! execution as [`Owned`](crate::Owned): released when it ends, stopped when it
//! is cancelled. An unobserved spawn leaves its answer in the table until the
//! execution ends, when dropping it sends the reply to the caller's inbox.
//! `agents.send` queues requests without awaiting.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bruh_core::Registry;
use bruh_core::diagnostics::model_error;
use bruh_core::execution::Handoffs;
use bruh_core::provider::ProviderId;
use bruh_core::tool::{
    Async, Concurrency, Done, Exposure, MessageKind, MessageSent, MessageTarget, Tool, ToolCtx,
    ToolDef, ToolOut,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool::{describe_created, list, provider_schema};
use crate::{Agents, Answer, Create, Life, Sent};

/// The operations' names: per agent, never copied to another.
pub(crate) const NAMES: [&str; 7] = [
    "agents.spawn",
    "agents.ask",
    "agents.send",
    "agents.list",
    "agents.models",
    "agents.stop",
    "agents.delete",
];

#[derive(Clone, Copy)]
enum Kind {
    Spawn,
    Ask,
    Send,
    List,
    Models,
    Stop,
    Delete,
}

pub(crate) struct ScriptOp {
    agents: Agents,
    me: String,
    life: Option<Life>,
    kind: Kind,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    name: String,
    #[serde(default)]
    task: Option<String>,
    /// Await the task's answer instead of returning once it is queued.
    #[serde(default)]
    wait: bool,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskArgs {
    name: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    to: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsArgs {
    #[serde(default)]
    provider: Option<ProviderId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameArgs {
    name: String,
}

/// Register `me`'s operations in `registry`, nested, when it has a coordinator
/// to call them from: without one they could never be called. Its own native
/// tools ([`crate::AgentTools`]) come with them, under the same condition.
pub(crate) fn register(
    registry: &Registry,
    agents: &Agents,
    me: &str,
    life: Option<Life>,
) -> Result<(), bruh_core::tool::Rejected> {
    let snapshot = registry.snapshot();
    let coordinated = snapshot.all_specs().iter().any(|spec| {
        snapshot
            .get(&spec.name)
            .is_some_and(|tool| tool.coordinator().is_some())
    });
    if !coordinated {
        return Ok(());
    }
    let mut set = bruh_core::tool::ToolSet::new();
    for kind in [
        Kind::Spawn,
        Kind::Ask,
        Kind::Send,
        Kind::List,
        Kind::Models,
        Kind::Stop,
        Kind::Delete,
    ] {
        let op = ScriptOp {
            agents: agents.clone(),
            me: me.to_string(),
            life,
            kind,
        };
        let def = op.definition();
        set.push(Arc::new(op), def);
    }
    for (op, def) in crate::panel::operations(agents, me, life) {
        set.push(Arc::new(op), def);
    }
    registry.register_set(set)?.set_exposure(Exposure::Nested)?;
    // Native tools that act as this agent, built from its own authority.
    let caller = crate::Caller::new(agents.clone(), me, life);
    let own = agents.shared.agent_tools.lock().unwrap().clone();
    for tools in own {
        registry
            .register_set(tools.tools(caller.clone()))?
            .set_exposure(Exposure::Nested)?;
    }
    Ok(())
}

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn create_parameters(task_desc: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": string("Lowercase letters, digits, - and _."),
            "task": string(task_desc),
            "wait": {
                "type": "boolean",
                "description": "With a task: true makes awaiting the spawn wait for the task's answer (needs a script). Default false: the spawn settles once the agent exists and its task is queued, and the answer arrives in your inbox."
            },
            "provider": provider_schema("Default yours; explicit provider type and instance name."),
            "model": string("Default yours, or the provider's default when the provider differs."),
            "effort": string("Default yours."),
            "computer": string("Pin its execution target; default inherit yours. Discover active targets with compute.list({})."),
            "cwd": string("Its directory on that computer: relative to yours on the same target, otherwise the target's working directory."),
            "tools": {
                "type": "array",
                "items": { "type": "string" },
                "description": "A subset of your tools, by exact name; default all of them."
            }
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

impl ScriptOp {
    fn definition(&self) -> ToolDef {
        let (name, description, parameters) = match self.kind {
            Kind::Spawn => (
                "agents.spawn",
                "Start an agent and queue its optional first task. agents.spawn({name, task?, \
                 ...}) settles as soon as the agent exists and its task is queued, like \
                 agents.send: it resolves to the creation summary and \"Request #N queued for \
                 NAME. Its final reply will arrive in your inbox.\" It never waits for the task, \
                 so a long task cannot hold the script past its wall time; the reply wakes you \
                 after the script ends. Pass wait: true to await the agent's answer instead, \
                 the text an inbox reply would carry, including any held-turn fallback. \
                 It rejects when the answering turn fails, Stop covers the request, or the \
                 agent is deleted or paused. Later unread requests can survive Stop. Run a script that waits on \
                 agents with background: true, or use agents.ask for a follow-up. The agent \
                 belongs to this script: cancelling the script stops its turn; ending lets it \
                 go. An answer you did not take, or that you took before the script failed, \
                 timed out or was cancelled, reaches your inbox instead.",
                create_parameters(
                    "Its first request, queued for its first turn.",
                ),
            ),
            Kind::Ask => (
                "agents.ask",
                "Ask an agent below you and await its answer. Call it as agents.ask(name, \
                 message): it resolves to the text an inbox reply would carry, including any \
                 held-turn fallback. It rejects when the answering turn fails, Stop covers the \
                 request, or the agent is deleted or paused. Later unread requests can survive \
                 Stop. Run a script that awaits agents with background: \
                 true. An untaken answer, or one taken before the script failed, timed out \
                 or was cancelled, reaches your inbox instead. agents.send queues without awaiting.",
                json!({
                    "type": "object",
                    "properties": {
                        "name": string("The agent: one you created, or one below it."),
                        "message": string("The request.")
                    },
                    "required": ["name", "message"],
                    "additionalProperties": false
                }),
            ),
            Kind::Send => (
                "agents.send",
                "Message an agent without awaiting. Sent to a descendant, it queues a request \
                 whose final reply arrives in your inbox; sent to your creator, a sibling, or \
                 root, it queues a note that expects no reply.",
                json!({
                    "type": "object",
                    "properties": {
                        "to": string("The agent to message."),
                        "message": string("The message.")
                    },
                    "required": ["to", "message"],
                    "additionalProperties": false
                }),
            ),
            Kind::List => (
                "agents.list",
                "List every agent and what it is doing.",
                json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            ),
            Kind::Models => (
                "agents.models",
                "List the providers and models an agent can run on, with context windows and effort levels.",
                json!({
                    "type": "object",
                    "properties": {
                        "provider": provider_schema("Optional: list only this provider instance's models.")
                    },
                    "additionalProperties": false
                }),
            ),
            Kind::Stop => (
                "agents.stop",
                "Stop an agent's current turn or settle idle held replies as stopped. It keeps its conversation and independent tasks.",
                json!({
                    "type": "object",
                    "properties": {
                        "name": string("The agent to stop.")
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            ),
            Kind::Delete => (
                "agents.delete",
                "Remove an agent and any agents it created.",
                json!({
                    "type": "object",
                    "properties": {
                        "name": string("The agent to delete.")
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            ),
        };
        ToolDef {
            name: name.into(),
            description: description.into(),
            parameters,
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        }
    }

    async fn spawn(&self, args: CreateArgs, ctx: &ToolCtx) -> Result<Value, String> {
        let location = self
            .agents
            .resolve_location_as(
                &self.me,
                self.life,
                args.computer.as_deref(),
                args.cwd.as_deref().map(Path::new),
                ctx,
            )
            .map_err(|error| model_error(&error))?;
        let handoffs = Handoffs::current();
        if args.wait && args.task.is_none() {
            return Err("wait: true needs a task to wait for".into());
        }
        if args.wait && handoffs.is_none() {
            return Err(NOT_IN_A_SCRIPT.into());
        }
        let request = Create {
            name: args.name.clone(),
            provider: args.provider,
            model: args.model,
            effort: args.effort,
            cwd: location.cwd,
            computer: location.computer,
            tools: args.tools,
        };
        let Some(task) = args.task else {
            let (entry, life) = self
                .agents
                .build_agent(&self.me, self.life, request)
                .await
                .map_err(|error| model_error(&error))?;
            if let Some(handoffs) = &handoffs {
                let _ = handoffs.hold(Box::new(crate::Owned::new(
                    self.agents.clone(),
                    &entry.name,
                    life,
                )));
            }
            return Ok(json!({
                "created": format!("{}. It is idle; agents.ask it.", describe_created(&entry)),
            }));
        };
        if !args.wait {
            let (entry, life) = self
                .agents
                .build_agent(&self.me, self.life, request)
                .await
                .map_err(|error| model_error(&error))?;
            if let Some(handoffs) = &handoffs {
                let _ = handoffs.hold(Box::new(crate::Owned::new(
                    self.agents.clone(),
                    &entry.name,
                    life,
                )));
            }
            let summary = describe_created(&entry);
            // Created but not queued: the agent stays, like a failed send.
            let sent = self
                .agents
                .send_at(&self.me, &entry.name, &task, self.life)
                .map_err(|error| {
                    format!(
                        "{summary}, but its task was not queued: {}",
                        model_error(&error)
                    )
                })?;
            let Sent::Request { id } = sent else {
                unreachable!("a created agent is always below its creator")
            };
            return Ok(json!({
                "created": format!(
                    "{summary}. Request #{id} queued for {}. Its final reply will arrive in your inbox.",
                    entry.name
                ),
                "request": id,
            }));
        }
        let handoffs = handoffs.expect("checked");
        let started = self
            .agents
            .create_with_task_as(&self.me, self.life, request, &task)
            .await
            .map_err(|error| model_error(&error))?;
        let created = format!(
            "{}. Request #{} queued for {}.",
            describe_created(&started.agent),
            started.answer.request(),
            started.agent.name,
        );
        // A script cancelled meanwhile stops the agent it no longer awaits.
        let _ = handoffs.hold(Box::new(started.owned));
        let ticket = hand_over(&handoffs, started.answer)?;
        Ok(json!({ "created": created, "handoff": ticket }))
    }

    /// The ticket and request number, and the request as sent: its answer is
    /// read from the ticket when the execution ends, if it took it.
    async fn ask(&self, args: AskArgs) -> Result<(Value, MessageSent), String> {
        let handoffs = Handoffs::current().ok_or(NOT_IN_A_SCRIPT)?;
        self.agents
            .revive(&args.name)
            .await
            .map_err(|error| model_error(&error))?;
        let answer = self
            .agents
            .ask_at(&self.me, &args.name, &args.message, self.life)
            .map_err(|error| model_error(&error))?;
        let request = answer.request();
        let mut sent = MessageSent::new(
            MessageTarget::Agent(args.name.clone()),
            MessageKind::Request,
            request.to_string(),
            &args.message,
        )
        .awaited(None);
        let ticket = hand_over(&handoffs, answer)?;
        sent.handoff = Some(ticket);
        Ok((json!({ "handoff": ticket, "request": request }), sent))
    }

    /// What to tell the model, and the message as sent.
    async fn send_text(&self, to: &str, message: &str) -> Result<(String, MessageSent), String> {
        self.agents
            .revive(to)
            .await
            .map_err(|error| model_error(&error))?;
        let sent = self
            .agents
            .send_at(&self.me, to, message, self.life)
            .map_err(|error| model_error(&error))?;
        let target = MessageTarget::Agent(to.to_owned());
        Ok(match sent {
            Sent::Note => (
                format!("Note queued for {to}. Notes get no reply."),
                MessageSent::new(target, MessageKind::Note, String::new(), message),
            ),
            Sent::Request { id } => (
                format!(
                    "Request #{id} queued for {to}. Its final reply will arrive in your inbox."
                ),
                MessageSent::new(target, MessageKind::Request, id.to_string(), message),
            ),
        })
    }
}

const NOT_IN_A_SCRIPT: &str =
    "awaiting an agent needs a script execution; use agents.send to queue a request";

/// Give the execution the answer to await. An execution that has already
/// ended gives it back; dropping it sends the answer to the inbox.
pub(crate) fn hand_over(handoffs: &Handoffs, answer: Answer) -> Result<u64, String> {
    let settle = Box::new(answer.settle());
    handoffs
        .put_settled(Box::pin(AnswerValue(answer)), settle)
        .map_err(|_| "the script has ended; the answer will reach your inbox".to_string())
}

/// An [`Answer`] as a handoff value: the answer as a JSON string, or the
/// reason it has none.
struct AnswerValue(Answer);

impl std::future::Future for AnswerValue {
    type Output = Result<Value, String>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx).map(|outcome| {
            outcome
                .map(Value::String)
                .map_err(|unanswered| unanswered.0)
        })
    }
}

#[async_trait]
impl Tool for ScriptOp {
    fn output_schema(&self) -> Option<Value> {
        match self.kind {
            Kind::Spawn => Some(json!({
                "type": "object",
                "properties": {
                    "created": { "type": "string" },
                    "handoff": { "type": "integer", "minimum": 1 },
                    "request": { "type": "integer", "minimum": 1 }
                },
                "required": ["created"],
                "additionalProperties": false
            })),
            Kind::Ask => Some(json!({
                "type": "object",
                "properties": {
                    "handoff": { "type": "integer", "minimum": 1 },
                    "request": { "type": "integer", "minimum": 1 }
                },
                "required": ["handoff", "request"],
                "additionalProperties": false
            })),
            Kind::Send | Kind::List | Kind::Models | Kind::Stop | Kind::Delete => None,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        match self.kind {
            Kind::Spawn => match serde_json::from_value(args) {
                Ok(args) => match self.spawn(args, ctx).await {
                    Ok(value) => ToolOut::Done(Done::json(value)),
                    Err(error) => ToolOut::err(error),
                },
                Err(error) => ToolOut::err(format!("bad arguments: {error}")),
            },
            Kind::Ask => match serde_json::from_value(args) {
                Ok(args) => match self.ask(args).await {
                    Ok((value, sent)) => {
                        ToolOut::Done(Done::json(value).with_messages(vec![sent], 0))
                    }
                    Err(error) => ToolOut::err(error),
                },
                Err(error) => ToolOut::err(format!("bad arguments: {error}")),
            },
            Kind::Send => match serde_json::from_value::<SendArgs>(args) {
                Ok(args) => match self.send_text(&args.to, &args.message).await {
                    Ok((text, sent)) => ToolOut::Done(Done::ok(text).with_messages(vec![sent], 0)),
                    Err(error) => ToolOut::err(error),
                },
                Err(error) => ToolOut::err(format!("bad arguments: {error}")),
            },
            Kind::List => {
                if !args.as_object().is_some_and(|m| m.is_empty()) && !args.is_null() {
                    return ToolOut::err("bad arguments: agents.list takes no arguments");
                }
                ToolOut::ok(list(&self.agents, &self.me))
            }
            Kind::Models => match serde_json::from_value::<ModelsArgs>(args) {
                Ok(args) => match self.agents.models(&self.me, args.provider.as_ref()).await {
                    Ok(text) => ToolOut::ok(text),
                    Err(error) => ToolOut::err(model_error(&error)),
                },
                Err(error) => ToolOut::err(format!("bad arguments: {error}")),
            },
            Kind::Stop => match serde_json::from_value::<NameArgs>(args) {
                Ok(args) => match self.agents.stop_as(Some(&self.me), self.life, &args.name) {
                    Ok(()) => ToolOut::ok(format!(
                        "Stopping {}'s turn. Unread requests queued after the turn was marked Running \
                         (or after Stop if it came first) stay queued. Requests already queued \
                         at that cutoff or read by the turn receive a stopped reply with any \
                         partial work. The agent keeps its conversation and can run again.",
                        args.name
                    )),
                    Err(error) => ToolOut::err(model_error(&error)),
                },
                Err(error) => ToolOut::err(format!("bad arguments: {error}")),
            },
            Kind::Delete => match serde_json::from_value::<NameArgs>(args) {
                Ok(args) => match self.agents.delete_as(Some(&self.me), self.life, &args.name) {
                    Ok(names) => ToolOut::ok(format!("Deleted {}.", names.join(", "))),
                    Err(error) => ToolOut::err(model_error(&error)),
                },
                Err(error) => ToolOut::err(format!("bad arguments: {error}")),
            },
        }
    }
}
