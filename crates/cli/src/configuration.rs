//! Application component registrations shared by terminal and web frontends.
use anyhow::Result;
use bruh_config::{
    Config,
    runtime::{Runtime, Values},
};
use bruh_core::{compaction, managed::Managed, retry::RetryPolicy};

pub(crate) mod plugins;
pub(crate) mod providers;

pub struct Components {
    pub runtime: Runtime<Config>,
    pub compactor: Managed<compaction::Instance>,
    pub retry: Managed<RetryPolicy>,
    pub agent_limits: Managed<bruh_agents::Limits>,
    pub script_limits: Managed<bruh_script::Limits>,
    pub tool_exposure: Managed<bruh_core::tool::ToolSettings>,
    /// `featureflags.tools_mcp_only`, live, for the MCP reconciler.
    pub mcp_exposure: tokio::sync::watch::Receiver<bruh_core::Exposure>,
    /// Live `secrets` configuration section.
    pub secrets: bruh_config::runtime::Section<bruh_config::SecretsSettings>,
    /// `speech`, read by each dictation as it starts.
    pub speech: tokio::sync::watch::Receiver<bruh_speech::Settings>,
    /// `prompt` as it was at startup: the system prompt is composed once.
    pub prompt: bruh_config::PromptSettings,
    /// `skills` as it was at startup: skills are discovered once.
    pub skills: bruh_config::SkillsSettings,
    /// Live `computer_providers`. Sandbox templates are read at lifecycle
    /// operation boundaries; a frontend with computers revokes a changed or
    /// removed SSH provider's computer through it.
    pub computer_providers: bruh_config::runtime::Section<
        std::collections::BTreeMap<String, bruh_computers::ConfiguredProvider>,
    >,
}
impl Components {
    pub async fn new(config: Config) -> Result<Self> {
        let sections = config.sections();
        let prompt = config.prompt.clone();
        let skills = config.skills.clone();
        let mut runtime = Runtime::new(config, sections);
        let compactor = runtime
            .register(
                "compaction",
                |c| c.compaction.clone(),
                Values(|config: compaction::Config| {
                    config.validate()?;
                    Ok(compaction::build(config))
                }),
            )
            .await?;
        let retry = runtime
            .register(
                "retry",
                |c| c.retry.policy(),
                Values(|policy: RetryPolicy| {
                    policy.validate()?;
                    Ok(policy)
                }),
            )
            .await?;
        let agent_limits = runtime
            .register(
                "agents",
                |c| c.agents.clone(),
                Values(|settings: bruh_config::AgentSettings| {
                    anyhow::ensure!(settings.max_live > 0, "agents.max_live must be positive");
                    Ok(bruh_agents::Limits {
                        agents: settings.max_live,
                        ..Default::default()
                    })
                }),
            )
            .await?;
        let script_limits = runtime
            .register(
                "script",
                |c| c.script.clone(),
                Values(|settings: bruh_config::ScriptSettings| {
                    settings.validate().map_err(anyhow::Error::msg)?;
                    Ok(settings.limits())
                }),
            )
            .await?;
        let tool_exposure = runtime
            .register(
                "tools",
                |c| c.tools.clone(),
                Values(|settings: bruh_config::ToolsSettings| {
                    settings.validate().map_err(anyhow::Error::msg)?;
                    Ok(settings.tool_settings())
                }),
            )
            .await?;
        // The terminal's own sections: the host's terminal reads them when it
        // starts, and a running one keeps what it read.
        runtime.project("palette", |c| c.palette.clone(), |p| crate::palette(&p))?;
        let mcp_exposure = runtime.project(
            "featureflags",
            |c| c.featureflags.tools_mcp_only,
            bruh_mcp::exposure,
        )?;
        runtime.project("tui", |c| c.tui.clone(), |tui| scrollback(&tui))?;
        let speech = runtime.project("speech", |c| c.speech.clone(), |s| speech(&s))?;
        runtime.restart_required(
            "version",
            |c| c.version,
            "configuration schema version changed",
        )?;
        runtime.restart_required(
            "selection",
            |c| c.selection.clone(),
            "startup selection does not replace an active session's model",
        )?;
        // Existing sandboxes retain their saved creation spec, not changing defaults.
        let computer_providers = runtime.reconciled(
            "computer_providers",
            |c| c.computer_providers.clone(),
            bruh_config::runtime::Retirement::Revoke,
        )?;
        runtime.restart_required(
            "prompt",
            |c| c.prompt.clone(),
            "the system prompt is composed at startup; restart to change it",
        )?;
        runtime.restart_required(
            "scratchpad",
            |c| c.scratchpad.clone(),
            "restart the host to use the new scratch directory; files are not moved",
        )?;
        runtime.restart_required(
            "skills",
            |c| c.skills.clone(),
            "skills are discovered at startup; restart to change where",
        )?;
        // The process's `LiveProviders` reconciles `providers` once for every
        // session; a session's components only acknowledge the owner.
        runtime.project("providers", |_| (), |()| ())?;
        let secrets = runtime.try_reconciled(
            "secrets",
            |c| {
                c.secrets.validate().map_err(anyhow::Error::msg)?;
                Ok(c.secrets.clone())
            },
            bruh_config::runtime::Retirement::Revoke,
        )?;
        Ok(Self {
            runtime,
            compactor,
            retry,
            agent_limits,
            script_limits,
            tool_exposure,
            mcp_exposure,
            secrets,
            computer_providers,
            speech,
            prompt,
            skills,
        })
    }
}

/// `skills.claude` for skill discovery.
pub fn claude_skills(settings: &bruh_config::SkillsSettings) -> bruh_skills::Claude {
    bruh_skills::Claude {
        project: settings.claude.project,
        home: settings.claude.home,
    }
}

/// The process's dictation engine, following the `speech` section.
pub fn speech_engine(
    settings: tokio::sync::watch::Receiver<bruh_speech::Settings>,
) -> std::sync::Arc<bruh_speech::Engine> {
    std::sync::Arc::new(bruh_speech::Engine::new(std::sync::Arc::new(move || {
        settings.borrow().clone()
    })))
}

pub fn speech(settings: &bruh_config::SpeechSettings) -> bruh_speech::Settings {
    bruh_speech::Settings {
        languages: settings.languages.clone(),
        prompt: settings.prompt.clone(),
        source: settings.capture.terminal.source.clone(),
        server: settings.server.as_ref().map(|server| bruh_speech::Server {
            url: server.url.clone(),
            model: server.model.clone(),
            // Read when a dictation starts; a missing key is the server's 401 to say.
            api_key: match (&server.api_key_env, &server.api_key_file) {
                (Some(var), _) => std::env::var(var).ok(),
                (_, Some(file)) => std::fs::read_to_string(bruh_speech::expand(file))
                    .ok()
                    .map(|key| key.trim().to_string())
                    .filter(|key| !key.is_empty()),
                _ => None,
            },
            key_source: match (&server.api_key_env, &server.api_key_file) {
                (Some(var), _) => Some(format!("environment variable {var}")),
                (_, Some(file)) => Some(format!("file {}", file.display())),
                _ => None,
            },
        }),
        ..bruh_speech::Settings::default()
    }
}

pub fn scrollback(tui: &bruh_config::Tui) -> bruh_tui::Scrollback {
    bruh_tui::Scrollback {
        rebuild: tui.resize_scrollback == bruh_config::ResizeScrollback::Rebuild,
        items: tui.scrollback_items,
    }
}

pub fn diagnostics(
    runtime: &Runtime<Config>,
    emit: impl Fn(String) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let mut updates = runtime.diagnostics();
    tokio::spawn(async move {
        loop {
            match updates.recv().await {
                Ok(diagnostic) => emit(format!(
                    "configuration {}: {}",
                    diagnostic.section, diagnostic.message
                )),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod provider_settings_tests;

#[cfg(test)]
mod tool_exposure_tests;
