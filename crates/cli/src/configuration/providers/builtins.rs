//! The stock binary's provider registrations.

use anyhow::{Result, bail};
use bruh_core::provider::ProviderId;
use tokio::io::{AsyncBufReadExt, BufReader};

use super::{LoginFlow, Pay, ProviderKind, ProviderSetup, SetupRequirement};
use crate::ProcessPluginHost;

pub(crate) fn register(extensions: &mut ProcessPluginHost<'_>) -> Result<()> {
    extensions.register_provider(
        ProviderKind::new("anthropic", |_, settings| {
            bruh_anthropic::Anthropic::from_settings(settings)
        })
        .with_default_instance()
        .with_setup(
            ProviderSetup::new("Anthropic", "Claude models", Pay::Key).key(
                "api_key",
                "ANTHROPIC_API_KEY",
                "https://console.anthropic.com/settings/keys",
            ),
        ),
    )?;
    extensions.register_provider(
        ProviderKind::new(bruh_codex::NAME, |_, settings| {
            bruh_codex::Codex::from_settings(settings)
        })
        .with_default_instance()
        .with_interactive_login(codex_login)
        .with_setup(ProviderSetup::new(
            "ChatGPT / Codex",
            "Sign in with ChatGPT",
            Pay::Subscription,
        )),
    )?;
    extensions.register_provider(
        ProviderKind::new(bruh_claude_code_sdk::NAME, |_, settings| {
            bruh_claude_code_sdk::ClaudeCodeSdk::from_settings(settings)
        })
        .with_default_instance()
        .with_setup(ProviderSetup::new(
            "Claude Code SDK",
            "Use your Claude Code login on Linux",
            Pay::Subscription,
        ))
        .with_requirements(|settings, install| async move {
            let lines = bruh_claude_code_sdk::requirements(settings, install).await?;
            Ok(lines
                .into_iter()
                .map(|line| SetupRequirement {
                    text: line.text,
                    met: line.met,
                    action: line.action,
                    installable: line.installable,
                    error: line.error,
                    ..Default::default()
                })
                .collect())
        })
        .with_login(|_, _| async {
            bail!("use the official `claude auth login` command; bruh never handles Claude credentials")
        })
        .with_action("setup", "Install the pinned Claude Code SDK bridge", |_, _| async {
            let path = bruh_claude_code_sdk::setup().await?;
            println!("Claude Code SDK bridge installed at {}", path.display());
            println!("Authentication stays with Claude Code. Use `claude auth login` if needed.");
            Ok(())
        }),
    )?;
    extensions.register_provider(
        ProviderKind::new("kimi-code", |_, settings| {
            bruh_kimi_code::KimiCode::from_settings(settings)
        })
        .with_default_instance()
        .with_setup(
            // Its keys spend the membership's quota, so it is no pay-per-use key.
            ProviderSetup::new("Kimi Code", "Kimi membership", Pay::Subscription).key(
                "api_key",
                "KIMI_CODE_API_KEY",
                "https://www.kimi.ai/code/console",
            ),
        ),
    )?;
    extensions.register_provider(
        ProviderKind::new(bruh_google_ai::PLAN_PROVIDER, |_, settings| {
            bruh_google_ai::GoogleAi::plan_from_settings(settings)
        })
        .with_default_instance()
        .with_login(google_ai_ultra_login)
        .with_interactive_login(google_ai_ultra_interactive)
        .with_login_notice(bruh_google_ai::DATA_USE_NOTICE)
        .with_setup(ProviderSetup::new(
            "Google AI Ultra",
            "Not usable yet: Google has not enabled bruh for the plan",
            Pay::Subscription,
        ))
        .with_logout(google_ai_ultra_logout),
    )?;
    extensions.register_provider(
        ProviderKind::new(bruh_google_ai::API_KEY_PROVIDER, |_, settings| {
            bruh_google_ai::GoogleAi::api_key_from_settings(settings)
        })
        .with_default_instance()
        .with_setup(ProviderSetup::new("Gemini", "Google's models", Pay::Key).key(
            "api_key",
            "GEMINI_API_KEY",
            "https://aistudio.google.com/apikey",
        ))
        .with_login(|_, _| async {
            bail!(
                "the gemini provider uses an API key: set GEMINI_API_KEY or providers.gemini.<name>.api_key"
            );
        }),
    )?;
    extensions.register_provider(
        ProviderKind::new("deepseek", |_, settings| {
            bruh_deepseek::DeepSeek::from_settings(settings)
        })
        .with_default_instance()
        .with_setup(
            ProviderSetup::new("DeepSeek", "DeepSeek models", Pay::Key).key(
                "api_key",
                "DEEPSEEK_API_KEY",
                "https://platform.deepseek.com/api_keys",
            ),
        ),
    )?;
    extensions.register_provider(
        ProviderKind::new("openai-compat", |_, settings| {
            bruh_openai_compat::OpenAiCompat::from_settings(settings)
        })
        .with_default_instance()
        .with_setup(
            ProviderSetup::new(
                "OpenAI-compatible server",
                "Ollama, vLLM, OpenRouter, a gateway",
                Pay::Server,
            )
            .key("api_key", "OPENAI_API_KEY", "")
            .server("base_url", "OPENAI_BASE_URL", "http://127.0.0.1:11434/v1"),
        ),
    )?;
    Ok(())
}

/// ChatGPT sign-in; the provider owns the OAuth protocol and where the
/// credential is saved (its `auth_path`, or Codex CLI's `~/.codex/auth.json`).
async fn codex_login(
    _: ProviderId,
    settings: bruh_codex::Settings,
    mut flow: LoginFlow,
) -> Result<()> {
    let login = match settings.auth_path {
        Some(path) => bruh_codex::begin_login_at(path).await?,
        None => bruh_codex::begin_login().await?,
    };
    flow.show_url(login.url())?;
    login.complete_with_manual(flow.manual_input()).await
}

async fn google_ai_ultra_login(id: ProviderId, settings: bruh_google_ai::Settings) -> Result<()> {
    // Before consent, so a user on confidential code can stop here.
    eprintln!("{}\n", bruh_google_ai::DATA_USE_NOTICE);
    let login = bruh_google_ai::begin_login(&settings).await?;
    eprintln!(
        "Open this URL to sign in with Google (Google AI Ultra plan):\n{}",
        login.url()
    );
    if let Err(error) = crate::open_browser(login.url()) {
        eprintln!("Could not open a browser ({error}); open the URL above manually.");
    }
    eprintln!(
        "Waiting for Google. If the browser is on another machine, let its 127.0.0.1 page \
         fail, then paste the final redirect URL (or authorization code) here:"
    );
    let manual = async {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        lines.next_line().await.map_err(Into::into)
    };
    let signed_in = login.complete_with_manual(manual).await?;
    let account = signed_in.email.as_deref().unwrap_or("your Google account");
    if signed_in.plan_granted {
        eprintln!("Signed in as {account}; the Google AI Ultra plan permission was granted.");
        if settings.client_id.is_none() {
            eprintln!(
                "Plan requests work once Google has enabled bruh's sign-in client for the plan; \
                 until then Gemini may refuse them. See crates/google-ai/README.md."
            );
        }
        eprintln!("{}", bruh_google_ai::DATA_USE_NOTICE);
    } else {
        eprintln!(
            "Signed in as {account}, but the Google AI Ultra plan permission was not granted, so this provider is off. \
             Run `bruh providers {id} login` again and allow it on Google's consent screen."
        );
    }
    Ok(())
}

async fn google_ai_ultra_interactive(
    id: ProviderId,
    settings: bruh_google_ai::Settings,
    mut flow: LoginFlow,
) -> Result<()> {
    let login = bruh_google_ai::begin_login(&settings).await?;
    flow.show_url(login.url())?;
    let signed_in = login.complete_with_manual(flow.manual_input()).await?;
    anyhow::ensure!(
        signed_in.plan_granted,
        "The Google AI Ultra plan permission was not granted; allow it on Google's consent screen for {id}."
    );
    Ok(())
}

async fn google_ai_ultra_logout(_id: ProviderId, settings: bruh_google_ai::Settings) -> Result<()> {
    let signed_out = bruh_google_ai::sign_out(&settings).await?;
    match signed_out.email {
        Some(email) => eprintln!(
            "Signed out of {email}: the grant was revoked at Google and the stored credential deleted."
        ),
        None => eprintln!(
            "Signed out: the grant was revoked at Google and the stored credential deleted."
        ),
    }
    Ok(())
}
