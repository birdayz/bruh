//! Acting as an agent from native code: its `agents` tool's authority as calls,
//! and the per-agent native tools built on it.

use std::sync::Arc;

use anyhow::Result;
use bruh_core::action::Settings;
use bruh_core::item::Cost;
use bruh_core::tool::ToolSet;

use crate::{Agents, Create, Entry, Life, Started, inbox_of};

/// One agent's authority over the table, as calls: what its `agents` tool may do,
/// for native code acting as it (review). Every action is refused once that
/// incarnation is gone — deleted, or its session replaced — even if another agent
/// took its name, exactly as its tool's are. Cheap to clone.
#[derive(Clone)]
pub struct Caller {
    agents: Agents,
    me: String,
    life: Option<Life>,
}

impl Caller {
    pub(crate) fn new(agents: Agents, me: &str, life: Option<Life>) -> Self {
        Caller {
            agents,
            me: me.to_string(),
            life,
        }
    }

    /// The agent this acts as.
    pub fn name(&self) -> &str {
        &self.me
    }

    /// Create an agent below this one; see [`Agents::create`].
    pub async fn create(&self, request: Create) -> Result<Entry> {
        self.agents.create_as(&self.me, self.life, request).await
    }

    /// Create an agent below this one and ask it `task`; see
    /// [`Agents::create_with_task`].
    pub async fn create_with_task(&self, request: Create, task: &str) -> Result<Started> {
        self.agents
            .create_with_task_as(&self.me, self.life, request, task)
            .await
    }

    /// Ask an agent below this one and get its [`Answer`](crate::Answer); see
    /// [`Agents::ask`].
    pub fn ask(&self, to: &str, message: &str) -> Result<crate::Answer> {
        self.agents.ask_at(&self.me, to, message, self.life)
    }

    /// Delete an agent below this one, and those below it; see [`Agents::delete`].
    pub fn delete(&self, name: &str) -> Result<Vec<String>> {
        self.agents.delete_as(Some(&self.me), self.life, name)
    }

    /// This agent's model selection: what the agents it creates default to.
    pub fn settings(&self) -> Option<Settings> {
        let table = self.agents.shared.table.lock().unwrap();
        inbox_of(&table, &self.me)?.snapshot().settings
    }

    /// What `name` has spent so far, from the table's accounting of its turns.
    pub fn cost(&self, name: &str) -> Option<Cost> {
        self.agents.entry(name).map(|entry| entry.cost)
    }

    /// Run one of this agent's `panel.*` operations (`op` is `set`, `patch`,
    /// `remove`, `clear` or `list`) with the arguments a script would pass;
    /// its value, or the error a script would see.
    pub fn panel(&self, op: &str, args: serde_json::Value) -> Result<serde_json::Value, String> {
        crate::panel::call(&self.agents, &self.me, self.life, op, args)
    }

    /// Every live agent's name, the root's excluded.
    pub fn agent_names(&self) -> Vec<String> {
        self.agents
            .entries()
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }
}

/// Native tools each agent gets for itself, acting as it: built from its own
/// [`Caller`], registered nested beside its `agents` tool when its catalog has a
/// coordinator to call them from, and never copied from one agent to another.
pub trait AgentTools: Send + Sync {
    /// The names [`Self::tools`] registers.
    fn names(&self) -> Vec<String>;
    /// The tools, acting as `caller`.
    fn tools(&self, caller: Caller) -> ToolSet;
}

impl Agents {
    /// `me`'s authority as calls; see [`Caller`].
    pub fn caller(&self, me: &str) -> Caller {
        Caller::new(self.handle(), me, self.tool(me).life())
    }

    /// Give every agent registered from now on its own `tools`: the root when
    /// [`Self::register_tools`] runs, every created or restored agent as it is built.
    pub fn add_agent_tools(&self, tools: Arc<dyn AgentTools>) {
        self.shared.agent_tools.lock().unwrap().push(tools);
    }

    /// Names no agent copies from its creator: each agent's own native tools.
    pub(crate) fn own_tool_names(&self) -> Vec<String> {
        self.shared
            .agent_tools
            .lock()
            .unwrap()
            .iter()
            .flat_map(|tools| tools.names())
            .collect()
    }
}
