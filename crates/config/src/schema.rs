use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use bruh_core::provider::ProviderId;
use serde::{Deserialize, Serialize};

use crate::{ConfigOrigin, ValidationError};

const MAX_MCP_SERVERS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub selection: Option<Selection>,
    pub retry: RetrySettings,
    pub compaction: bruh_core::compaction::Config,
    pub agents: AgentSettings,
    pub script: ScriptSettings,
    #[serde(default, skip_serializing_if = "ToolsSettings::is_default")]
    pub tools: ToolsSettings,
    #[serde(default, skip_serializing_if = "FeatureFlags::is_default")]
    pub featureflags: FeatureFlags,
    #[serde(default, skip_serializing_if = "Palette::is_empty")]
    pub palette: Palette,
    #[serde(default, skip_serializing_if = "Tui::is_default")]
    pub tui: Tui,
    /// Named instances by provider type. Settings remain opaque to configuration.
    /// Omitted types keep their built-in default instance; an explicit map
    /// replaces it, including an empty map which disables that type.
    pub providers: BTreeMap<String, BTreeMap<String, serde_yaml::Value>>,
    #[serde(deserialize_with = "deserialize_mcp")]
    pub mcp: Mcp,
    /// Providers only: sandbox templates and SSH hosts. Computers are not
    /// configuration; saved sandboxes live in [`sandboxes_path`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub computer_providers: BTreeMap<String, bruh_computers::ConfiguredProvider>,
    /// The removed `computers` section. A file that still has one loads, the
    /// value is ignored, and the next write drops it.
    #[serde(default, rename = "computers", skip_serializing)]
    pub retired_computers: Retired,
    #[serde(default, skip_serializing_if = "SecretsSettings::is_default")]
    pub secrets: SecretsSettings,
    #[serde(default, skip_serializing_if = "SpeechSettings::is_default")]
    pub speech: SpeechSettings,
    #[serde(default, skip_serializing_if = "PromptSettings::is_default")]
    pub prompt: PromptSettings,
    #[serde(default, skip_serializing_if = "ScratchpadSettings::is_default")]
    pub scratchpad: ScratchpadSettings,
    #[serde(default, skip_serializing_if = "SkillsSettings::is_default")]
    pub skills: SkillsSettings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            selection: None,
            retry: RetrySettings::default(),
            compaction: bruh_core::compaction::Config::default(),
            agents: AgentSettings::default(),
            script: ScriptSettings::default(),
            tools: ToolsSettings::default(),
            featureflags: FeatureFlags::default(),
            palette: Palette::default(),
            tui: Tui::default(),
            providers: BTreeMap::new(),
            mcp: Mcp::default(),
            computer_providers: BTreeMap::new(),
            retired_computers: Retired,
            secrets: SecretsSettings::default(),
            speech: SpeechSettings::default(),
            prompt: PromptSettings::default(),
            scratchpad: ScratchpadSettings::default(),
            skills: SkillsSettings::default(),
        }
    }
}

impl Config {
    /// Keep this exhaustive: adding a field requires assigning an application owner.
    pub fn sections(&self) -> [&'static str; 18] {
        let Self {
            version: _,
            selection: _,
            retry: _,
            compaction: _,
            agents: _,
            script: _,
            tools: _,
            featureflags: _,
            palette: _,
            tui: _,
            providers: _,
            mcp: _,
            computer_providers: _,
            retired_computers: _,
            secrets: _,
            speech: _,
            prompt: _,
            scratchpad: _,
            skills: _,
        } = self;
        [
            "version",
            "selection",
            "retry",
            "compaction",
            "agents",
            "script",
            "tools",
            "featureflags",
            "palette",
            "tui",
            "providers",
            "mcp",
            "computer_providers",
            "secrets",
            "speech",
            "prompt",
            "scratchpad",
            "skills",
        ]
    }
}

/// A removed section: accepts and ignores any value, and is never written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Retired;
impl<'de> Deserialize<'de> for Retired {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

/// Retry settings for both provider calls and agent-level resampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetrySettings {
    pub max_retries: u32,
    pub backoff: RetryBackoffSettings,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            max_retries: bruh_core::retry::RetryPolicy::default().max_retries,
            backoff: RetryBackoffSettings::default(),
        }
    }
}

impl RetrySettings {
    pub fn policy(&self) -> bruh_core::retry::RetryPolicy {
        bruh_core::retry::RetryPolicy {
            max_retries: self.max_retries,
            initial_backoff_ms: self.backoff.initial_ms,
            max_backoff_ms: self.backoff.max_ms,
        }
    }
}

/// The retry schedule when there is no provider-supplied deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryBackoffSettings {
    pub initial_ms: u64,
    pub max_ms: u64,
}

impl Default for RetryBackoffSettings {
    fn default() -> Self {
        let policy = bruh_core::retry::RetryPolicy::default();
        Self {
            initial_ms: policy.initial_backoff_ms,
            max_ms: policy.max_backoff_ms,
        }
    }
}

/// Model-facing tool surface. Capabilities and source exposure are unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsSettings {
    pub mode: ToolMode,
    #[serde(skip_serializing_if = "ReadSettings::is_default")]
    pub read: ReadSettings,
    #[serde(skip_serializing_if = "EditSettings::is_default")]
    pub edit: EditSettings,
    #[serde(skip_serializing_if = "WriteSettings::is_default")]
    pub write: WriteSettings,
    #[serde(skip_serializing_if = "ScriptToolSettings::is_default")]
    pub script: ScriptToolSettings,
    #[serde(skip_serializing_if = "OneShotSettings::is_default")]
    pub one_shot: OneShotSettings,
}

/// `tools.read`: the most text one `read` returns, in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReadSettings {
    pub max_bytes: u64,
}

impl Default for ReadSettings {
    fn default() -> Self {
        Self {
            max_bytes: bruh_core::tools::DEFAULT_READ_MAX_BYTES as u64,
        }
    }
}

impl ReadSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `tools.one_shot`: settings for one-shot runs (`-p`, `--prompt-stdin`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OneShotSettings {
    /// Seconds to wait for background tasks after the model goes idle.
    /// `None` waits indefinitely; `Some(0)` stops them at the final answer.
    pub background_wait_secs: Option<u64>,
}

impl OneShotSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `tools.edit`: which design `edit` uses (`docs/specs/tools.md#strategies`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditSettings {
    pub strategy: bruh_core::tools::EditStrategy,
}

impl EditSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `tools.write`: what `write` says when it overwrites an existing file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WriteSettings {
    pub existing: bruh_core::tools::WriteExisting,
}

impl WriteSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `tools.script`: what the `script` tool advertises about writing text
/// (`docs/specs/scripting.md#text-blocks`). A switch is `on`/`off` or a
/// boolean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptToolSettings {
    /// The `text` parameter: named raw strings, `T.name` in the script. On
    /// by default; `off` opts out.
    #[serde(with = "on_off")]
    pub text: bool,
}

impl Default for ScriptToolSettings {
    fn default() -> Self {
        Self { text: true }
    }
}

impl ScriptToolSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `prompt`: optional parts of the system prompt (`docs/specs/context.md`).
/// Read when a session's prompt is composed, at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptSettings {
    /// Solve tasks from their requirements, not their checks
    /// (`bruh_core::INTEGRITY_PROMPT`). Off by default.
    #[serde(with = "on_off")]
    pub integrity: bool,
}

impl PromptSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `scratchpad`: where session scratchpads live (`docs/specs/scratchpad.md`).
/// Read at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScratchpadSettings {
    /// The directory holding every session's scratchpad, in place of
    /// `~/.bruh/scratch`. Absolute, or `~/` for the home directory. Its
    /// parent must exist; the directory itself is created private (0700).
    pub dir: Option<PathBuf>,
}

impl ScratchpadSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// `dir` with a leading `~/` resolved against `$HOME`.
    pub fn dir(&self) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        Some(match dir.strip_prefix("~") {
            Ok(rest) => std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(rest),
            Err(_) => dir.clone(),
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        let Some(dir) = self.dir() else {
            return Ok(());
        };
        if !dir.is_absolute() {
            return Err(format!(
                "scratchpad.dir must be absolute or start with ~/: {}",
                dir.display()
            ));
        }
        if dir.file_name().is_none()
            || dir
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(format!(
                "scratchpad.dir must name a directory below another, without '..': {}",
                dir.display()
            ));
        }
        Ok(())
    }
}

/// `skills`: where skills are discovered (`docs/specs/plugins.md`).
/// Read when a session discovers its skills, at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsSettings {
    pub claude: ClaudeSkillsSettings,
}

impl SkillsSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `skills.claude`: Claude Code's `.claude/skills` folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeSkillsSettings {
    /// `.claude/skills` from the working directory up to the repository
    /// root. On by default.
    #[serde(with = "on_off")]
    pub project: bool,
    /// `~/.claude/skills`. Off by default: personal Claude Code skills are
    /// loaded only when opted in.
    #[serde(with = "on_off")]
    pub home: bool,
}

impl Default for ClaudeSkillsSettings {
    fn default() -> Self {
        Self {
            project: true,
            home: false,
        }
    }
}

/// A switch written `on`/`off` (YAML 1.2 reads both as strings) or as a
/// boolean; saved as `on`/`off`.
mod on_off {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(on: &bool, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(if *on { "on" } else { "off" })
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Word(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Bool(on) => Ok(on),
            Raw::Word(word) if word == "on" => Ok(true),
            Raw::Word(word) if word == "off" => Ok(false),
            Raw::Word(word) => Err(serde::de::Error::custom(format!(
                "expected on or off, not {word:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    Standard,
    Minimal,
    /// The default: `script` is the only direct tool, everything else is a
    /// function inside it.
    #[default]
    Script,
}

impl ToolsSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.read.max_bytes == 0 {
            return Err("tools.read.max_bytes must be positive".into());
        }
        Ok(())
    }

    pub fn tool_settings(&self) -> bruh_core::tool::ToolSettings {
        bruh_core::tool::ToolSettings {
            exposure: self.exposure_policy(),
            builtins: bruh_core::tool::BuiltinSettings {
                edit: self.edit.strategy,
                write: self.write.existing,
                script_text: self.script.text,
                read_max_bytes: usize::try_from(self.read.max_bytes).unwrap_or(usize::MAX),
            },
        }
    }

    pub fn exposure_policy(&self) -> bruh_core::tool::ExposurePolicy {
        match self.mode {
            ToolMode::Standard => bruh_core::tool::ExposurePolicy::Source,
            ToolMode::Minimal => bruh_core::tool::ExposurePolicy::DirectOnly(
                ["bash", "write", "read", "edit", "tasks", "script"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            ),
            ToolMode::Script => bruh_core::tool::ExposurePolicy::DirectOnly(
                ["script"].into_iter().map(String::from).collect(),
            ),
        }
    }
}

/// Dictation into the prompt (`docs/specs/speech.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeechSettings {
    /// Candidate languages as Whisper's codes; empty is any.
    pub languages: Vec<String>,
    /// Vocabulary that helps spelling, such as project names.
    pub prompt: String,
    #[serde(skip_serializing_if = "SpeechCaptureSettings::is_default")]
    pub capture: SpeechCaptureSettings,
    /// Where speech is recognised; without one there is no dictation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<SpeechServer>,
}

/// The frontend captures audio before passing it on to the recognizer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeechCaptureSettings {
    pub terminal: SpeechTerminalSettings,
}

impl SpeechCaptureSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Capture settings local to the terminal, not the recognizer or browser.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeechTerminalSettings {
    /// The PipeWire source a terminal records from; empty is the default.
    pub source: String,
}

/// A server speaking OpenAI's `/v1/audio/transcriptions`: another bruh's
/// `bruh web`, whisper.cpp's `whisper-server`, speaches, OpenAI, Groq.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechServer {
    pub url: String,
    #[serde(default = "whisper_1")]
    pub model: String,
    /// The Bearer key, read from this environment variable...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// ...or from this file (`~/` is the home directory), never the config itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<PathBuf>,
}

fn whisper_1() -> String {
    "whisper-1".into()
}

impl Default for SpeechSettings {
    fn default() -> Self {
        Self {
            languages: vec!["de".into(), "en".into()],
            prompt: String::new(),
            capture: SpeechCaptureSettings::default(),
            server: None,
        }
    }
}

impl SpeechSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(code) = self.languages.iter().find(|code| {
            !(2..=3).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_lowercase())
        }) {
            return Err(format!(
                "speech.languages: {code:?} is not a language code such as de or en"
            ));
        }
        if let Some(server) = &self.server {
            if !(server.url.starts_with("http://") || server.url.starts_with("https://")) {
                return Err(format!(
                    "speech.server.url must be an http(s) URL, got {:?}",
                    server.url
                ));
            }
            if server.api_key_env.is_some() && server.api_key_file.is_some() {
                return Err("speech.server: set api_key_env or api_key_file, not both".into());
            }
        }
        Ok(())
    }
}

/// Switches for behaviour being rolled out. Unknown flags are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeatureFlags {
    /// MCP tools are reachable only from `script`, not as provider tools.
    pub tools_mcp_only: bool,
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self {
            tools_mcp_only: true,
        }
    }
}

impl FeatureFlags {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

pub const DEFAULT_SECRETS_TTL_SECS: u64 = 300;
pub const MAX_SECRETS_TTL_SECS: u64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecretsSettings {
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    pub enabled: bool,
    pub default_ttl_secs: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vaults: BTreeMap<String, VaultSettings>,
}

impl Default for SecretsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            default_ttl_secs: DEFAULT_SECRETS_TTL_SECS,
            vaults: BTreeMap::new(),
        }
    }
}

impl SecretsSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.default_ttl_secs == 0 || self.default_ttl_secs > MAX_SECRETS_TTL_SECS {
            return Err(format!(
                "secrets.default_ttl_secs must be between 1 and {MAX_SECRETS_TTL_SECS}"
            ));
        }
        for (name, vault) in &self.vaults {
            if !is_valid_vault_name(name) {
                return Err(format!(
                    "invalid secrets vault name `{name}`; use non-empty [A-Za-z0-9_-]"
                ));
            }
            vault.validate(name)?;
        }
        Ok(())
    }
}

fn is_valid_vault_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VaultSettings {
    Bitwarden(BitwardenVaultSettings),
}

impl VaultSettings {
    pub fn validate(&self, name: &str) -> Result<(), String> {
        match self {
            Self::Bitwarden(settings) => settings.validate(name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BitwardenVaultSettings {
    pub server: String,
    pub email: String,
    pub expose_usernames: ExposeUsernamesMode,
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    pub enabled: bool,
}

impl Default for BitwardenVaultSettings {
    fn default() -> Self {
        Self {
            server: String::new(),
            email: String::new(),
            expose_usernames: ExposeUsernamesMode::default(),
            enabled: true,
        }
    }
}

impl BitwardenVaultSettings {
    pub fn validate(&self, name: &str) -> Result<(), String> {
        let server = self.server.trim();
        let parsed = url::Url::parse(server).map_err(|_| {
            format!(
                "secrets.vaults.{name}.server must be a valid https:// URL (or http:// on loopback)"
            )
        })?;
        let is_https = parsed.scheme().eq_ignore_ascii_case("https");
        let is_http_loopback =
            parsed.scheme().eq_ignore_ascii_case("http") && is_loopback_url(&parsed);
        if !(is_https || is_http_loopback) || parsed.host().is_none() {
            return Err(format!(
                "secrets.vaults.{name}.server must be an https:// URL (or http:// on loopback)"
            ));
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(format!(
                "secrets.vaults.{name}.server must not contain credentials, query strings, or fragments"
            ));
        }
        // bruh's direct client would have to present Bitwarden's own CLI
        // client identity to the hosted cloud; only self-hosted servers.
        let host = parsed
            .host_str()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if ["bitwarden.com", "bitwarden.eu"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        {
            return Err(format!(
                "secrets.vaults.{name}.server: hosted Bitwarden Cloud (bitwarden.com, bitwarden.eu) is not supported; \
                 bruh's direct client would have to present the OAuth client identity of Bitwarden's official CLI. \
                 Use a self-hosted Bitwarden or Vaultwarden server"
            ));
        }
        if self.email.trim().is_empty() {
            return Err(format!("secrets.vaults.{name}.email must not be empty"));
        }
        Ok(())
    }
}

fn is_loopback_url(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExposeUsernamesMode {
    #[default]
    False,
    Masked,
    True,
}

impl Serialize for ExposeUsernamesMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::False => serializer.serialize_bool(false),
            Self::Masked => serializer.serialize_str("masked"),
            Self::True => serializer.serialize_bool(true),
        }
    }
}

impl<'de> Deserialize<'de> for ExposeUsernamesMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ModeVisitor;
        impl<'de> serde::de::Visitor<'de> for ModeVisitor {
            type Value = ExposeUsernamesMode;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("false, \"masked\", or true")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(if v {
                    ExposeUsernamesMode::True
                } else {
                    ExposeUsernamesMode::False
                })
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match v {
                    "masked" => Ok(ExposeUsernamesMode::Masked),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(v), &self)),
                }
            }
        }
        deserializer.deserialize_any(ModeVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSettings {
    /// Live child agents per session, excluding the root.
    pub max_live: usize,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self { max_live: 50 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptSettings {
    pub source: bruh_script::SourceLimits,
    pub execution: ScriptExecutionSettings,
    /// Retired: scripts have no CPU budget. Accepted, kept when the file is
    /// saved, and ignored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_time_ms: Option<u64>,
    /// Interpreter heap: what a script can hold in memory.
    pub heap_bytes: usize,
    /// Model-facing result envelope; larger results are cut and saved to a file.
    pub result_bytes: usize,
    /// Host calls per execution: a runaway-loop backstop, not a work budget.
    pub max_calls: usize,
}

impl Default for ScriptSettings {
    fn default() -> Self {
        let limits = bruh_script::Limits::default();
        Self {
            source: limits.source,
            execution: ScriptExecutionSettings::default(),
            cpu_time_ms: None,
            heap_bytes: limits.heap_bytes,
            result_bytes: limits.result_bytes,
            max_calls: limits.max_calls,
        }
    }
}

/// Deadlines vary by execution mode; other limits are shared.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptExecutionSettings {
    pub foreground: ScriptForegroundSettings,
    pub background: ScriptBackgroundSettings,
}

/// Defaults when a foreground script does not request a timeout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptForegroundSettings {
    /// Whole-execution deadline, including host waits such as child processes.
    pub wall_time_ms: u64,
}

impl Default for ScriptForegroundSettings {
    fn default() -> Self {
        Self {
            wall_time_ms: duration_ms(bruh_script::Limits::default().wall_time),
        }
    }
}

/// Maximum task lifetime, also the default for background scripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptBackgroundSettings {
    /// Whole-execution deadline: long enough to await agents.
    pub wall_time_ms: u64,
}

impl Default for ScriptBackgroundSettings {
    fn default() -> Self {
        Self {
            wall_time_ms: duration_ms(bruh_script::Limits::default().background_wall_time),
        }
    }
}

fn duration_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl ScriptSettings {
    /// Zero never disables a budget.
    pub fn validate(&self) -> Result<(), String> {
        self.source.validate()?;
        for (name, value) in [
            (
                "execution.foreground.wall_time_ms",
                self.execution.foreground.wall_time_ms,
            ),
            (
                "execution.background.wall_time_ms",
                self.execution.background.wall_time_ms,
            ),
            (
                "heap_bytes",
                u64::try_from(self.heap_bytes).unwrap_or(u64::MAX),
            ),
            (
                "result_bytes",
                u64::try_from(self.result_bytes).unwrap_or(u64::MAX),
            ),
            (
                "max_calls",
                u64::try_from(self.max_calls).unwrap_or(u64::MAX),
            ),
        ] {
            if value == 0 {
                return Err(format!("script.{name} must be positive"));
            }
        }
        Ok(())
    }

    /// The interpreter limits these settings select; unconfigured limits keep defaults.
    pub fn limits(&self) -> bruh_script::Limits {
        bruh_script::Limits {
            source: self.source.clone(),
            wall_time: std::time::Duration::from_millis(self.execution.foreground.wall_time_ms),
            background_wall_time: std::time::Duration::from_millis(
                self.execution.background.wall_time_ms,
            ),
            heap_bytes: self.heap_bytes,
            result_bytes: self.result_bytes,
            max_calls: self.max_calls,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Tui {
    /// Which display to use unless overridden on the command line.
    #[serde(skip_serializing_if = "is_default")]
    pub renderer: TuiRenderer,
    pub resize_scrollback: ResizeScrollback,
    /// Newest display entries one rebuild or resume writes to native
    /// scrollback; 0 writes them all.
    #[serde(skip_serializing_if = "Tui::is_default_items")]
    pub scrollback_items: usize,
    /// The full-screen terminal's background; `auto` asks the terminal.
    #[serde(skip_serializing_if = "is_default")]
    pub theme: TuiTheme,
    /// The colours the full-screen terminal draws with; `auto` reads the
    /// environment.
    #[serde(skip_serializing_if = "is_default")]
    pub colors: TuiColors,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TuiRenderer {
    Inline,
    #[default]
    Fullscreen,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TuiTheme {
    #[default]
    Auto,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ColorsShape")]
pub enum TuiColors {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "truecolor")]
    TrueColor,
    #[serde(rename = "256")]
    Ansi256,
    #[serde(rename = "16")]
    Ansi16,
    #[serde(rename = "none")]
    None,
}

/// `colors: 256` is a number in YAML, `colors: "256"` a string: both.
#[derive(Deserialize)]
#[serde(untagged)]
enum ColorsShape {
    Number(u64),
    Name(String),
}

impl TryFrom<ColorsShape> for TuiColors {
    type Error = String;

    fn try_from(shape: ColorsShape) -> Result<Self, String> {
        let name = match shape {
            ColorsShape::Number(n) => n.to_string(),
            ColorsShape::Name(name) => name,
        };
        Ok(match name.as_str() {
            "auto" => Self::Auto,
            "truecolor" => Self::TrueColor,
            "256" => Self::Ansi256,
            "16" => Self::Ansi16,
            "none" => Self::None,
            other => {
                return Err(format!(
                    "unknown colors `{other}`; one of auto, truecolor, 256, 16, none"
                ));
            }
        })
    }
}

impl Default for Tui {
    fn default() -> Self {
        Self {
            renderer: TuiRenderer::default(),
            resize_scrollback: ResizeScrollback::default(),
            scrollback_items: Self::DEFAULT_ITEMS,
            theme: TuiTheme::default(),
            colors: TuiColors::default(),
        }
    }
}

impl Tui {
    pub const DEFAULT_ITEMS: usize = 30;

    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn is_default_items(items: &usize) -> bool {
        *items == Self::DEFAULT_ITEMS
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResizeScrollback {
    #[default]
    Rebuild,
    Preserve,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub provider: ProviderId,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Palette {
    #[serde(default, skip_serializing_if = "StatusPalette::is_empty")]
    pub status: StatusPalette,
    #[serde(default, skip_serializing_if = "StatePalette::is_empty")]
    pub state: StatePalette,
    #[serde(default, skip_serializing_if = "MarkdownPalette::is_empty")]
    pub markdown: MarkdownPalette,
    #[serde(default, skip_serializing_if = "TurnPalette::is_empty")]
    pub turns: TurnPalette,
    #[serde(default, skip_serializing_if = "SyntaxPalette::is_empty")]
    pub syntax: SyntaxPalette,
    #[serde(default, skip_serializing_if = "AgentPalette::is_empty")]
    pub agents: AgentPalette,
}

impl Palette {
    fn is_empty(&self) -> bool {
        self.status.is_empty()
            && self.state.is_empty()
            && self.markdown.is_empty()
            && self.turns.is_empty()
            && self.syntax.is_empty()
            && self.agents.is_empty()
    }
}

/// The colours agents are told apart by. Each agent takes one from `pool` by
/// its name, so it keeps it across restarts; the root has its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentPalette {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<Vec<Rgb>>,
}

impl AgentPalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// The built-in colour schemes `palette.syntax.colorscheme` may name. The TUI
/// defines them; the CLI's tests hold the two lists equal, so an unknown name
/// is rejected here with the rest of a bad candidate.
pub const COLORSCHEMES: &[&str] = &[
    "tokyonight",
    "catppuccin",
    "dracula",
    "gruvbox",
    "monokai",
    "onedark",
    "ansi",
];

/// Code colours, the way Neovim configures them: a colour scheme, then single
/// highlight groups replaced by name (`@keyword`, `DiffAdd`, ...).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct SyntaxPalette {
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "colorscheme"
    )]
    pub colorscheme: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub highlights: BTreeMap<String, Highlight>,
}

impl SyntaxPalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

fn colorscheme<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let name = String::deserialize(d)?;
    if COLORSCHEMES.contains(&name.as_str()) {
        Ok(Some(name))
    } else {
        Err(serde::de::Error::custom(format!(
            "unknown colorscheme `{name}`; built in: {}",
            COLORSCHEMES.join(", ")
        )))
    }
}

/// One highlight group, as `nvim_set_hl` takes it. A bare colour is shorthand
/// for `{ fg: colour }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "HighlightShape")]
pub struct Highlight {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<Rgb>,
    #[serde(skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub underline: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HighlightShape {
    Colour(Rgb),
    Full(HighlightFields),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HighlightFields {
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    bold: bool,
    italic: bool,
    underline: bool,
}

impl From<HighlightShape> for Highlight {
    fn from(shape: HighlightShape) -> Self {
        match shape {
            HighlightShape::Colour(fg) => Self {
                fg: Some(fg),
                ..Self::default()
            },
            HighlightShape::Full(f) => Self {
                fg: f.fg,
                bg: f.bg,
                bold: f.bold,
                italic: f.italic,
                underline: f.underline,
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct StatusPalette {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreground: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_background: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_background: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_foreground: Option<Rgb>,
}

impl StatusPalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct StatePalette {
    #[serde(default, skip_serializing_if = "StateStylePalette::is_empty")]
    pub waiting: StateStylePalette,
    #[serde(default, skip_serializing_if = "StateStylePalette::is_empty")]
    pub provider: StateStylePalette,
    #[serde(default, skip_serializing_if = "StateStylePalette::is_empty")]
    pub tool_call: StateStylePalette,
}

impl StatePalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct StateStylePalette {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<Rgb>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreground: Option<Rgb>,
}

impl StateStylePalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct MarkdownPalette {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Rgb>,
}

impl MarkdownPalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Missing pools use frontend defaults; an explicit empty pool disables shading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TurnPalette {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<Vec<Rgb>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bruh: Option<Vec<Rgb>>,
}

impl TurnPalette {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb([u8; 3]);

impl Rgb {
    pub const fn new(red: u8, green: u8, blue: u8) -> Self {
        Self([red, green, blue])
    }

    pub fn components(self) -> [u8; 3] {
        self.0
    }

    fn parse(value: &str) -> Result<Self, String> {
        let Some(hex) = value.strip_prefix('#') else {
            return Err("colour must start with `#`".into());
        };
        if hex.len() != 6 || !hex.is_ascii() {
            return Err("colour must contain exactly six hexadecimal digits".into());
        }
        let byte = |at| {
            u8::from_str_radix(&hex[at..at + 2], 16)
                .map_err(|_| "colour contains a non-hexadecimal digit".to_string())
        };
        Ok(Self([byte(0)?, byte(2)?, byte(4)?]))
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0[0], self.0[1], self.0[2])
    }
}

impl Serialize for Rgb {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// Default for [`Mcp::max_output_bytes`]. MCP servers often return JSON
/// re-escaped inside a JSON string, which runs near 1.5 bytes per token, so
/// this is still roughly 20k tokens.
pub const DEFAULT_MCP_MAX_OUTPUT_BYTES: usize = 30_000;

/// Default for [`Mcp::catalog_ttl_seconds`].
pub const DEFAULT_MCP_CATALOG_TTL: CatalogTtl = CatalogTtl::Seconds(300);

/// How long a discovered MCP tool catalog is trusted before a model step
/// rediscovers it. Written as a non-negative integer of seconds or `never`.
/// A shorter `ttlMs` from the server wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogTtl {
    /// `0` rediscovers before every model step.
    Seconds(u64),
    /// No TTL of bruh's own: the server's `ttlMs`, `list_changed`
    /// notifications and reconnects refresh the catalog.
    Never,
}

impl CatalogTtl {
    /// `None` for [`CatalogTtl::Never`].
    pub fn duration(self) -> Option<std::time::Duration> {
        match self {
            Self::Seconds(seconds) => Some(std::time::Duration::from_secs(seconds)),
            Self::Never => None,
        }
    }
}

impl Serialize for CatalogTtl {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Seconds(seconds) => serializer.serialize_u64(*seconds),
            Self::Never => serializer.serialize_str("never"),
        }
    }
}

impl<'de> Deserialize<'de> for CatalogTtl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = CatalogTtl;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("catalog_ttl_seconds as a non-negative integer of seconds or `never`")
            }

            fn visit_u64<E: serde::de::Error>(self, seconds: u64) -> Result<CatalogTtl, E> {
                Ok(CatalogTtl::Seconds(seconds))
            }

            fn visit_i64<E: serde::de::Error>(self, seconds: i64) -> Result<CatalogTtl, E> {
                u64::try_from(seconds)
                    .map(CatalogTtl::Seconds)
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(seconds), &self))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<CatalogTtl, E> {
                match text {
                    "never" => Ok(CatalogTtl::Never),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(text), &self)),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// The `mcp` section: the configured servers and the settings shared by all
/// of their tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mcp {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServer>,
    /// Longest tool-result text passed to the model; longer results are saved
    /// to a file and the model gets the head plus its path.
    #[serde(default = "default_mcp_max_output_bytes")]
    pub max_output_bytes: usize,
    /// How long every server's discovered catalog is trusted, unless the
    /// server overrides it. See [`McpServer::catalog_ttl_seconds`].
    #[serde(
        default = "default_mcp_catalog_ttl",
        skip_serializing_if = "is_default_mcp_catalog_ttl"
    )]
    pub catalog_ttl_seconds: CatalogTtl,
}

impl Default for Mcp {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            max_output_bytes: DEFAULT_MCP_MAX_OUTPUT_BYTES,
            catalog_ttl_seconds: DEFAULT_MCP_CATALOG_TTL,
        }
    }
}

impl Mcp {
    /// The effective catalog TTL of a configured server: its own override, or
    /// the section's. `None` for a server that is not configured.
    pub fn catalog_ttl(&self, server: &str) -> Option<CatalogTtl> {
        let server = self.servers.get(server)?;
        Some(
            server
                .catalog_ttl_seconds
                .unwrap_or(self.catalog_ttl_seconds),
        )
    }
}

fn default_mcp_max_output_bytes() -> usize {
    DEFAULT_MCP_MAX_OUTPUT_BYTES
}

fn default_mcp_catalog_ttl() -> CatalogTtl {
    DEFAULT_MCP_CATALOG_TTL
}

fn is_default_mcp_catalog_ttl(ttl: &CatalogTtl) -> bool {
    *ttl == DEFAULT_MCP_CATALOG_TTL
}

/// Before `servers` existed, `mcp` was the server map itself. Such a file
/// still loads, and the next write saves it in the sectioned shape. The
/// presence of `servers` is what selects the current shape.
fn deserialize_mcp<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Mcp, D::Error> {
    use serde::de::Error;
    let value = serde_yaml::Value::deserialize(deserializer)?;
    let sectioned = match &value {
        serde_yaml::Value::Null => return Ok(Mcp::default()),
        serde_yaml::Value::Mapping(map) => map.contains_key("servers"),
        _ => true,
    };
    if sectioned {
        serde_yaml::from_value(value).map_err(D::Error::custom)
    } else {
        Ok(Mcp {
            servers: serde_yaml::from_value(value).map_err(D::Error::custom)?,
            ..Mcp::default()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    pub enabled: bool,
    /// Overrides [`Mcp::catalog_ttl_seconds`] for this server. Not part of
    /// the connection: changing it reconnects nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_ttl_seconds: Option<CatalogTtl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio: Option<StdioMcpServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpMcpServer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StdioMcpServer {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpMcpServer {
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "HttpMcpTransport::is_auto")]
    pub transport: HttpMcpTransport,
    /// Allow unauthenticated, unencrypted HTTP to non-loopback hosts. This
    /// does not enable OAuth on HTTP.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_insecure_http: bool,
}

impl HttpMcpServer {
    pub fn validated_url(&self) -> Result<url::Url, ValidationError> {
        validate_mcp_url(&self.url, self.allow_insecure_http)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpMcpTransport {
    #[default]
    Auto,
    StreamableHttp,
    Sse,
}

impl HttpMcpTransport {
    fn is_auto(&self) -> bool {
        *self == Self::Auto
    }
}

/// Strict URL policy when there is no per-server insecure HTTP opt-in.
pub fn mcp_url(value: &str) -> Result<url::Url, ValidationError> {
    validate_mcp_url(value, false)
}

fn validate_mcp_url(value: &str, allow_insecure_http: bool) -> Result<url::Url, ValidationError> {
    let url = url::Url::parse(value).map_err(|_| ValidationError::new("invalid MCP/OAuth URL"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || url.scheme() == "http" && (loopback || allow_insecure_http))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(ValidationError::new(
            "MCP/OAuth URL must use HTTPS or permitted HTTP, without userinfo or fragment (non-loopback HTTP requires allow_insecure_http)",
        ));
    }
    Ok(url)
}

fn enabled() -> bool {
    true
}

fn is_enabled(enabled: &bool) -> bool {
    *enabled
}

/// Provider settings are opaque; only their container shape and identities are shared.
fn validate_provider_definitions(config: &Config) -> Result<(), ValidationError> {
    for (kind, instances) in &config.providers {
        ProviderId::default_instance(kind)
            .validate()
            .map_err(|error| ValidationError::new(format!("providers.{kind}: {error}")))?;
        for (name, settings) in instances {
            let id = ProviderId::new(kind, name);
            id.validate().map_err(|error| {
                ValidationError::new(format!("providers.{kind}.{name}: {error}"))
            })?;
            if !matches!(
                settings,
                serde_yaml::Value::Mapping(_) | serde_yaml::Value::Null
            ) {
                return Err(ValidationError::new(format!(
                    "provider `{id}` settings must be an object or null"
                )));
            }
        }
    }
    if let Some(selection) = &config.selection {
        selection
            .provider
            .validate()
            .map_err(|error| ValidationError::new(format!("selection.provider: {error}")))?;
    }
    Ok(())
}

/// Validate cross-field invariants and resolve source-relative paths.
pub fn validate(mut config: Config, origin: &ConfigOrigin) -> Result<Config, ValidationError> {
    validate_provider_definitions(&config)?;
    if config.agents.max_live == 0 {
        return Err(ValidationError::new("agents.max_live must be positive"));
    }
    config
        .retry
        .policy()
        .validate()
        .map_err(|error| ValidationError::new(error.to_string()))?;
    config.script.validate().map_err(ValidationError::new)?;
    config.secrets.validate().map_err(ValidationError::new)?;
    config.speech.validate().map_err(ValidationError::new)?;
    config.scratchpad.validate().map_err(ValidationError::new)?;
    for (id, provider) in &mut config.computer_providers {
        provider
            .validate(id)
            .map_err(|error| ValidationError::new(format!("computer provider {id}: {error}")))?;
        let bruh_computers::ConfiguredProvider::Ssh { ssh } = provider else {
            continue;
        };
        for path in [&mut ssh.identity_file, &mut ssh.known_hosts]
            .into_iter()
            .flatten()
        {
            if path.is_relative() {
                let base = origin.base_dir().ok_or_else(|| {
                    ValidationError::new(format!(
                        "computer provider {id}: relative controller path needs a config directory"
                    ))
                })?;
                *path = base.join(&*path);
            }
        }
    }
    if config.mcp.max_output_bytes == 0 {
        return Err(ValidationError::new(
            "mcp.max_output_bytes must be greater than zero",
        ));
    }
    if config.mcp.servers.len() > MAX_MCP_SERVERS {
        return Err(ValidationError::new(format!(
            "too many MCP servers: have {}, maximum is {MAX_MCP_SERVERS}",
            config.mcp.servers.len()
        )));
    }
    for (id, server) in &mut config.mcp.servers {
        if id.is_empty()
            || id.ends_with('.')
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        {
            return Err(ValidationError::new(format!(
                "invalid MCP server ID `{id}`; use non-empty [A-Za-z0-9_.-] and do not end in `.`"
            )));
        }
        match (&mut server.stdio, &server.http) {
            (Some(stdio), None) => {
                if stdio.command.is_empty() {
                    return Err(ValidationError::new(format!(
                        "MCP server `{id}` has an empty stdio command"
                    )));
                }
                if let Some(cwd) = &mut stdio.cwd
                    && cwd.is_relative()
                {
                    let base = origin.base_dir().ok_or_else(|| ValidationError::new(format!(
                        "MCP server `{id}` has a relative cwd but its source has no base directory"
                    )))?;
                    *cwd = base.join(&*cwd);
                }
            }
            (None, Some(http)) => {
                http.validated_url()?;
                for (name, value) in &http.headers {
                    if name.is_empty()
                        || !name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
                        || value.bytes().any(|c| c < 32 || c == 127)
                        || [
                            "host",
                            "content-length",
                            "transfer-encoding",
                            "last-event-id",
                            "mcp-session-id",
                            "mcp-protocol-version",
                            "accept",
                            "content-type",
                        ]
                        .iter()
                        .any(|reserved| name.eq_ignore_ascii_case(reserved))
                    {
                        return Err(ValidationError::new(format!(
                            "MCP server `{id}` has an invalid or reserved HTTP header"
                        )));
                    }
                }
            }
            _ => {
                return Err(ValidationError::new(format!(
                    "MCP server `{id}` must have exactly one of stdio or http"
                )));
            }
        }
    }
    Ok(config)
}

pub fn default_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".bruh")
        .join("config.yaml")
}

pub fn load(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    parse_config_text(path, &text)
}

pub fn save_selection(path: &Path, selection: Selection) -> Result<()> {
    save_selection_after(path, selection, |_| Ok(()))
}

/// `before` is given what the file will hold, right before it is replaced.
fn save_selection_after(
    path: &Path,
    selection: Selection,
    before: impl FnOnce(&Config) -> Result<()>,
) -> Result<()> {
    selection.provider.validate()?;
    let _lock = config_write_lock(path)?;
    // Read at the write point so unrelated live sections survive a picker action.
    let raw = read_config_text(path)?;
    let mut expected = match &raw {
        Some(text) => parse_config_text(path, text)?,
        None => Config::default(),
    };
    expected.version = 1;
    expected.selection = Some(selection.clone());

    let text = match patch_selection_yaml(raw.as_deref().unwrap_or(""), &selection) {
        Some(patched) if verify_patched_config(path, &patched, &expected) => patched,
        _ => serde_yaml::to_string(&expected)?,
    };
    check_config_size(&text)?;
    let staged = stage_private(path, text.as_bytes())?;
    before(&expected)?;
    staged.replace()
}

fn check_config_size(text: &str) -> Result<()> {
    let limit = crate::file::MAX_FILE_BYTES;
    anyhow::ensure!(
        text.len() as u64 <= limit,
        "configuration is larger than {limit} bytes"
    );
    Ok(())
}

/// Save what first-run setup decided (docs/specs/setup.md): `selection`, and a
/// server's `address` as (setting, value) of `id`. Unlike the other writers it
/// never rewrites the file for an address: where the setting cannot be added in
/// place, nothing is written and the error holds the lines to add by hand.
/// `before` runs once the edit is known to work, before the file is replaced.
/// When writing an address, `after_address` runs only after the rename and
/// parent sync. Both callbacks run under the config lock.
pub fn save_provider_setup(
    path: &Path,
    id: &ProviderId,
    address: Option<(&str, &str)>,
    selection: Option<Selection>,
    before: impl FnOnce(&Config) -> Result<()>,
    after_address: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some((setting, value)) = address else {
        return match selection {
            Some(selection) => save_selection_after(path, selection, |expected| {
                validate_for_write(path, expected)?;
                before(expected)
            }),
            None => {
                let _lock = config_write_lock(path)?;
                let raw = read_config_text(path)?.unwrap_or_default();
                check_config_size(&raw)?;
                let current = parse_config_text(path, &raw)?;
                validate_for_write(path, &current)?;
                before(&current)
            }
        };
    };
    id.validate()?;
    let _lock = config_write_lock(path)?;
    let raw = read_config_text(path)?.unwrap_or_default();
    let current = parse_config_text(path, &raw)?;
    let mut expected = current.clone();
    expected.version = 1;
    let entry = expected
        .providers
        .entry(id.kind.clone())
        .or_default()
        .entry(id.name.clone())
        .or_default();
    if entry.is_null() {
        *entry = serde_yaml::Value::Mapping(Default::default());
    }
    if let Some(settings) = entry.as_mapping_mut() {
        settings.insert(setting.into(), value.into());
    }
    let keys = ["providers", &id.kind, &id.name, setting];
    let scalar = serde_yaml::to_string(value)?;
    let mut patched = Some(strip_root_entry(&raw, "computers"));
    if let Some(selection) = selection {
        patched = patched.and_then(|text| patch_selection_yaml(&text, &selection));
        expected.selection = Some(selection);
    }
    let patched = patched
        .and_then(|text| patch_nested_yaml(&text, &keys, scalar.trim_end()))
        .filter(|text| verify_patched_config(path, text, &expected))
        .with_context(|| {
            format!(
                "{} cannot be edited in place; add this to it:\n{}",
                path.display(),
                nested_yaml(&keys, scalar.trim_end(), 0, "\n")
            )
        })?;
    validate_for_write(path, &expected)?;
    check_config_size(&patched)?;
    let staged = stage_private(path, patched.as_bytes())?;
    before(&current)?;
    staged.replace()?;
    after_address()
}

pub fn save_mcp_enabled(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let _lock = config_write_lock(path)?;
    let raw = read_config_text(path)?;
    let mut expected = match &raw {
        Some(text) => parse_config_text(path, text)?,
        None => Config::default(),
    };
    let server = expected
        .mcp
        .servers
        .get_mut(id)
        .ok_or_else(|| anyhow::anyhow!("MCP server is no longer configured"))?;
    server.enabled = enabled;

    if let Some(text) = &raw
        && let Some(patched) = patch_mcp_enabled_yaml(text, id, enabled, &expected.mcp)
        && verify_patched_config(path, &patched, &expected)
    {
        return write_private(path, patched.as_bytes());
    }
    save_config(path, &expected)
}

/// Rewrite MCP server `id` under the config lock. `update` receives the
/// server as the file configures it now (`None` when it does not) and returns
/// it as it should be, or `None` to remove it. The whole configuration is
/// validated before anything is written, and where the file allows only that
/// server's entry changes, keeping the rest of the file and its comments.
pub fn update_mcp_server(
    path: &Path,
    id: &str,
    update: impl FnOnce(Option<&McpServer>) -> Result<Option<McpServer>>,
) -> Result<()> {
    let _lock = config_write_lock(path)?;
    let raw = read_config_text(path)?;
    let mut expected = match &raw {
        Some(text) => parse_config_text(path, text)?,
        None => Config::default(),
    };
    expected.version = 1;
    match update(expected.mcp.servers.get(id))? {
        Some(server) => {
            expected.mcp.servers.insert(id.to_string(), server);
        }
        None => {
            expected.mcp.servers.remove(id);
        }
    }
    validate_for_write(path, &expected)?;
    if let Some(patched) = patch_mcp_server_yaml(raw.as_deref().unwrap_or(""), id, &expected)
        && verify_patched_config(path, &patched, &expected)
    {
        return write_private(path, patched.as_bytes());
    }
    save_config(path, &expected)
}

/// The settings every MCP server shares: `mcp.max_output_bytes`,
/// `mcp.catalog_ttl_seconds` and `featureflags.tools_mcp_only`. A value equal
/// to what the file already says is left as it is written.
pub fn save_mcp_settings(
    path: &Path,
    max_output_bytes: usize,
    catalog_ttl: CatalogTtl,
    tools_mcp_only: bool,
) -> Result<()> {
    let _lock = config_write_lock(path)?;
    let raw = read_config_text(path)?;
    let mut expected = match &raw {
        Some(text) => parse_config_text(path, text)?,
        None => Config::default(),
    };
    expected.version = 1;
    let mut changes: Vec<(&str, &str, String)> = Vec::new();
    if expected.mcp.max_output_bytes != max_output_bytes {
        expected.mcp.max_output_bytes = max_output_bytes;
        changes.push(("mcp", "max_output_bytes", max_output_bytes.to_string()));
    }
    if expected.mcp.catalog_ttl_seconds != catalog_ttl {
        expected.mcp.catalog_ttl_seconds = catalog_ttl;
        let value = match catalog_ttl {
            CatalogTtl::Seconds(seconds) => seconds.to_string(),
            CatalogTtl::Never => "never".to_string(),
        };
        changes.push(("mcp", "catalog_ttl_seconds", value));
    }
    if expected.featureflags.tools_mcp_only != tools_mcp_only {
        expected.featureflags.tools_mcp_only = tools_mcp_only;
        changes.push(("featureflags", "tools_mcp_only", tools_mcp_only.to_string()));
    }
    if changes.is_empty() {
        return Ok(());
    }
    validate_for_write(path, &expected)?;
    let mut patched = raw.map(|text| strip_root_entry(&text, "computers"));
    for (section, key, value) in &changes {
        patched = patched.and_then(|text| patch_yaml_scalar(&text, section, key, value));
    }
    if let Some(patched) = patched
        && verify_patched_config(path, &patched, &expected)
    {
        return write_private(path, patched.as_bytes());
    }
    save_config(path, &expected)
}

/// What the config hub would refuse is not written.
fn validate_for_write(path: &Path, config: &Config) -> Result<()> {
    let origin = match path.parent() {
        Some(parent) => crate::ConfigOrigin::rooted(parent),
        None => crate::ConfigOrigin::detached(),
    };
    validate(config.clone(), &origin)
        .map(|_| ())
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// Add only a new template or the exact same checked template. Never overwrite
/// a concurrently installed/repointed provider after an asynchronous probe.
pub fn save_computer_provider(
    path: &Path,
    name: &str,
    provider: &bruh_computers::ConfiguredProvider,
) -> Result<()> {
    provider.validate(name)?;
    let _lock = config_write_lock(path)?;
    let mut config = load(path)?;
    match config.computer_providers.get(name) {
        Some(existing) if existing == provider => return Ok(()),
        Some(_) => {
            bail!("provider already exists with different settings; refusing to overwrite it")
        }
        None => {}
    }
    config
        .computer_providers
        .insert(name.into(), provider.clone());
    save_config(path, &config)
}

/// Template removal does not remove contexts, keys, containers or workspace data.
pub fn remove_computer_provider(
    path: &Path,
    name: &str,
    expected: &bruh_computers::ConfiguredProvider,
) -> Result<()> {
    let _lock = config_write_lock(path)?;
    let mut config = load(path)?;
    let sandboxes = load_sandboxes(path)?;
    let references: Vec<_> = sandboxes
        .iter()
        .filter(|(_, sandbox)| sandbox.provider == name)
        .map(|(id, _)| id.as_str())
        .collect();
    if !references.is_empty() {
        bail!(
            "provider is referenced by saved sandboxes: {}; delete those sandboxes explicitly first",
            references.join(", ")
        );
    }
    match config.computer_providers.get(name) {
        None => return Ok(()),
        Some(existing) if existing == expected => {}
        _ => bail!("provider changed during removal; new settings retained"),
    }
    config.computer_providers.remove(name);
    save_config(path, &config)
}

/// Persist identity and the original creation spec BEFORE provisioning.
/// Repeating create with the same name/provider recovers that request.
pub fn reserve_sandbox(path: &Path, name: &str, provider: &str) -> Result<bruh_computers::Sandbox> {
    reserve_sandbox_with_spec(path, name, provider, None)
}

/// Persist a provider-resolved creation spec without interpreting its options.
/// Repeating with a different explicit spec must never repoint a saved request.
pub fn reserve_sandbox_with_spec(
    path: &Path,
    name: &str,
    provider: &str,
    spec: Option<bruh_computers::ConfiguredProvider>,
) -> Result<bruh_computers::Sandbox> {
    reserve_sandbox_record(path, name, provider, spec, None)
}

/// Save a prepared creation using the UUID journaled before contacting its host.
/// The caller must retain the reservation and journal if saving returns an error:
/// a visible rename followed by a failed directory fsync is not proof of absence.
pub fn reserve_sandbox_with_spec_and_id(
    path: &Path,
    name: &str,
    provider: &str,
    spec: Option<bruh_computers::ConfiguredProvider>,
    request_id: &str,
) -> Result<bruh_computers::Sandbox> {
    // Match the sandbox identity validation without allocating a different ID.
    if request_id.is_empty()
        || request_id.len() > 64
        || !request_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid sandbox creation request ID");
    }
    reserve_sandbox_record(path, name, provider, spec, Some(request_id))
}

fn reserve_sandbox_record(
    path: &Path,
    name: &str,
    provider: &str,
    spec: Option<bruh_computers::ConfiguredProvider>,
    request_id: Option<&str>,
) -> Result<bruh_computers::Sandbox> {
    bruh_computers::validate_id(name)?;
    let _lock = config_write_lock(path)?;
    let config = load(path)?;
    let mut sandboxes = load_sandboxes(path)?;
    if let Some(sandbox) = sandboxes.get(name) {
        if sandbox.provider != provider {
            bail!("computer already belongs to another provider");
        }
        if spec.as_ref().is_some_and(|spec| spec != &sandbox.config) {
            bail!("creation retry conflicts with the saved provider specification");
        }
        if request_id.is_some_and(|id| id != sandbox.request_id) {
            bail!("creation retry conflicts with the saved request ID");
        }
        return Ok(sandbox.clone());
    }
    if matches!(
        config.computer_providers.get(name),
        Some(bruh_computers::ConfiguredProvider::Ssh { .. })
    ) {
        bail!("name belongs to an SSH computer");
    }
    let definition = spec
        .as_ref()
        .or_else(|| config.computer_providers.get(provider))
        .context("unknown computer provider")?;
    let sandbox = bruh_computers::Sandbox {
        provider: provider.into(),
        request_id: request_id
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        config: definition.clone(),
    };
    sandbox.validate()?;
    sandboxes.insert(name.into(), sandbox.clone());
    save_sandboxes(path, &sandboxes)?;
    Ok(sandbox)
}

/// Forget only the record whose resources were actually deleted. A concurrent
/// edit/replacement must not be erased by an earlier operation's completion.
pub fn forget_sandbox(path: &Path, name: &str, expected: &bruh_computers::Sandbox) -> Result<()> {
    let _lock = config_write_lock(path)?;
    let mut sandboxes = load_sandboxes(path)?;
    match sandboxes.get(name) {
        None => return Ok(()),
        Some(saved) if saved == expected => {}
        _ => bail!("sandbox record changed during deletion; new record retained"),
    }
    sandboxes.remove(name);
    save_sandboxes(path, &sandboxes)
}

/// Where saved sandboxes live: bruh-owned state beside the config file, never
/// config itself.
pub fn sandboxes_path(config: &Path) -> PathBuf {
    let mut path = config.as_os_str().to_os_string();
    path.push(".sandboxes.json");
    path.into()
}

#[derive(Default, Serialize, Deserialize)]
struct SandboxRecords {
    #[serde(default)]
    sandboxes: BTreeMap<String, bruh_computers::Sandbox>,
}

/// Saved sandboxes by name. A missing file has none.
pub fn load_sandboxes(config: &Path) -> Result<BTreeMap<String, bruh_computers::Sandbox>> {
    let path = sandboxes_path(config);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let records: SandboxRecords =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    for (name, sandbox) in &records.sandboxes {
        bruh_computers::validate_id(name)
            .and_then(|()| sandbox.validate())
            .with_context(|| format!("{}: sandbox {name}", path.display()))?;
    }
    Ok(records.sandboxes)
}

/// Called under the config write lock.
fn save_sandboxes(
    config: &Path,
    sandboxes: &BTreeMap<String, bruh_computers::Sandbox>,
) -> Result<()> {
    let records = SandboxRecords {
        sandboxes: sandboxes.clone(),
    };
    let mut bytes = serde_json::to_vec_pretty(&records)?;
    bytes.push(b'\n');
    write_private(&sandboxes_path(config), &bytes)
}

pub(crate) fn config_lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

// Computer/MCP toggles and provider selection share atomic read/modify/write.
pub(crate) fn config_write_lock(path: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(config_lock_path(path))?;
    file.lock()?;
    Ok(file)
}

fn read_config_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Use the typed decoder first, preserving its unknown/duplicate field errors.
/// The second, untyped read only supplies migration help for rejected files.
pub(crate) fn decode_yaml(bytes: &[u8]) -> Result<Config, String> {
    serde_yaml::from_slice(bytes).map_err(|error| {
        serde_yaml::from_slice(bytes)
            .ok()
            .and_then(|value| moved_key(&value))
            .unwrap_or_else(|| error.to_string())
    })
}

fn moved_key(root: &serde_yaml::Value) -> Option<String> {
    for (section, from, to) in [
        ("tools", "read_max_bytes", "read.max_bytes"),
        (
            "tools",
            "one_shot_background_wait_secs",
            "one_shot.background_wait_secs",
        ),
        ("retry", "initial_backoff_ms", "backoff.initial_ms"),
        ("retry", "max_backoff_ms", "backoff.max_ms"),
        (
            "script",
            "wall_time_ms",
            "execution.foreground.wall_time_ms",
        ),
        (
            "script",
            "background_wall_time_ms",
            "execution.background.wall_time_ms",
        ),
        ("speech", "source", "capture.terminal.source"),
    ] {
        if root
            .get(section)
            .and_then(|value| value.get(from))
            .is_some()
        {
            return Some(format!("`{section}.{from}` has moved to `{section}.{to}`"));
        }
    }
    fn compaction(scope: &serde_yaml::Value, at: &str) -> Option<String> {
        let moves: &[(&str, &[&str])] = &[
            ("engine", &["strategy", "strategies.mask.fallback.strategy"]),
            (
                "mask",
                &[
                    "strategy",
                    "strategies.mask.min_freed_percent",
                    "strategies.mask.fallback",
                ],
            ),
            (
                "prompt",
                &[
                    "strategies.summary.prompt",
                    "strategies.chunked.prompt",
                    "strategies.mask.fallback.summary.prompt",
                ],
            ),
            (
                "summary_chars",
                &[
                    "strategies.summary.chars",
                    "strategies.chunked.chars",
                    "strategies.mask.fallback.summary.chars",
                ],
            ),
            (
                "structured_output",
                &[
                    "strategies.summary.structured_output",
                    "strategies.chunked.structured_output",
                    "strategies.mask.fallback.summary.structured_output",
                ],
            ),
            (
                "mask_min_freed_percent",
                &[
                    "strategies.mask.min_freed_percent",
                    "strategies.mask.fallback",
                ],
            ),
            (
                "tail_items",
                &["checkpoint.tail.items", "checkpoint.tail.bytes"],
            ),
            (
                "tail_bytes",
                &["checkpoint.tail.bytes", "checkpoint.tail.items"],
            ),
            (
                "reattach_bytes",
                &[
                    "checkpoint.reattach.bytes",
                    "checkpoint.reattach.file_bytes",
                ],
            ),
            (
                "reattach_file_bytes",
                &[
                    "checkpoint.reattach.file_bytes",
                    "checkpoint.reattach.bytes",
                ],
            ),
            ("file_ledger", &["checkpoint.file_ledger"]),
            ("transcript", &["checkpoint.transcript"]),
        ];
        for (from, paths) in moves {
            let Some(value) = scope.get(from) else {
                continue;
            };
            let paths = paths
                .iter()
                .map(|key| format!("`{at}.{key}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let note = match *from {
                "engine" => " The old `default` engine is called `summary`.",
                "structured_output" => " Use the option block of the effective summarizer.",
                // These legacy optional settings used null to inherit. In the
                // new checkpoint blocks, explicit null means off instead.
                _ if value.is_null() => {
                    " Old `null` meant unset: remove it without adding a replacement for this setting."
                }
                // Do not infer activation from a file limit or a strategy
                // block from one scope; migration needs the effective values.
                "reattach_bytes" if value.as_u64() == Some(0) => {
                    " Keep reattachment off in this scope."
                }
                _ => "",
            };
            return Some(format!(
                "`{at}.{from}` is no longer accepted. New paths: {paths}.{note} Rebuild whole blocks from the old effective settings, including inherited values. See https://github.com/birdayz/bruh/blob/main/docs/specs/plugins.md#migrating-from-flat-compaction-options"
            ));
        }
        None
    }
    let value = root.get("compaction")?;
    compaction(value, "compaction").or_else(|| {
        value
            .get("overrides")?
            .as_sequence()?
            .iter()
            .enumerate()
            .find_map(|(i, scope)| compaction(scope, &format!("compaction.overrides[{i}]")))
    })
}

fn parse_config_text(path: &Path, text: &str) -> Result<Config> {
    let config = decode_yaml(text.as_bytes())
        .map_err(|error| anyhow::anyhow!("parse {}: {error}", path.display()))?;
    if config.version != 1 {
        bail!(
            "{} has unsupported version {} (want 1)",
            path.display(),
            config.version
        );
    }
    validate_provider_definitions(&config)
        .with_context(|| format!("validate {}", path.display()))?;
    Ok(config)
}

fn verify_patched_config(path: &Path, patched: &str, expected: &Config) -> bool {
    parse_config_text(path, patched).is_ok_and(|parsed| parsed == *expected)
}

#[derive(Clone, Copy)]
struct YamlLine<'a> {
    start: usize,
    content_end: usize,
    end: usize,
    raw: &'a str,
}

#[derive(Clone)]
struct YamlEntry<'a> {
    key: String,
    key_line: usize,
    last_content_line: usize,
    inline_rest: &'a str,
}

fn split_yaml_lines(text: &str) -> Vec<YamlLine<'_>> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let rel_nl = bytes[start..].iter().position(|&b| b == b'\n');
        let (content_end, end) = match rel_nl {
            Some(pos) => {
                let nl = start + pos;
                let ce = if nl > start && bytes[nl - 1] == b'\r' {
                    nl - 1
                } else {
                    nl
                };
                (ce, nl + 1)
            }
            None => (bytes.len(), bytes.len()),
        };
        lines.push(YamlLine {
            start,
            content_end,
            end,
            raw: &text[start..content_end],
        });
        start = end;
    }
    lines
}

fn leading_spaces(s: &str) -> Option<usize> {
    let mut count = 0;
    for b in s.bytes() {
        match b {
            b' ' => count += 1,
            b'\t' => return None,
            _ => break,
        }
    }
    Some(count)
}

fn is_blank_or_comment(raw: &str) -> bool {
    let trimmed = raw.trim_start_matches(' ');
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn parse_yaml_key(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.is_empty()
        || bytes[0] == b'-'
        || bytes[0] == b'{'
        || bytes[0] == b'['
        || bytes[0] == b'#'
    {
        return None;
    }
    if bytes[0] == b'\'' {
        let mut i = 1;
        let mut key = String::new();
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    key.push('\'');
                    i += 2;
                    continue;
                }
                let rest = s[i + 1..].trim_start_matches(' ');
                let after = rest.strip_prefix(':')?;
                if after.is_empty() || after.starts_with([' ', '\t', '#']) {
                    return Some((key, after));
                }
                return None;
            }
            let ch = s[i..].chars().next()?;
            key.push(ch);
            i += ch.len_utf8();
        }
        return None;
    }
    if bytes[0] == b'"' {
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                let key: String = serde_yaml::from_str(&s[..=i]).ok()?;
                let rest = s[i + 1..].trim_start_matches(' ');
                let after = rest.strip_prefix(':')?;
                if after.is_empty() || after.starts_with([' ', '\t', '#']) {
                    return Some((key, after));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    // Unquoted scalar key: terminated by `:` followed by EOF, whitespace, or `#`.
    for (idx, _) in s.char_indices() {
        if bytes[idx] == b':' {
            let after = &s[idx + 1..];
            if after.is_empty() || after.starts_with([' ', '\t', '#']) {
                let key = s[..idx].trim_end_matches(' ');
                if key.is_empty() {
                    return None;
                }
                return Some((key.to_string(), after));
            }
        }
    }
    None
}

fn find_mapping_entries<'a>(
    lines: &[YamlLine<'a>],
    start_line: usize,
    end_line: usize,
    is_root: bool,
) -> Option<(usize, Vec<YamlEntry<'a>>, usize)> {
    let mut i = start_line;
    let mut doc_end_line = end_line;
    if is_root {
        while i < end_line {
            let raw = lines[i].raw;
            if is_blank_or_comment(raw) {
                i += 1;
                continue;
            }
            let trimmed = raw.trim();
            if trimmed == "---" || trimmed.starts_with("--- ") || trimmed.starts_with("---#") {
                i += 1;
            }
            break;
        }
    }

    let mut map_indent = None;
    while i < end_line {
        let raw = lines[i].raw;
        if is_blank_or_comment(raw) {
            i += 1;
            continue;
        }
        if is_root && raw.trim() == "..." {
            doc_end_line = i;
            break;
        }
        let indent = leading_spaces(raw)?;
        map_indent = Some(indent);
        break;
    }

    let Some(map_indent) = map_indent else {
        return Some((0, Vec::new(), doc_end_line));
    };

    let mut entries: Vec<YamlEntry<'a>> = Vec::new();
    let mut block_scalar_min_indent: Option<usize> = None;

    while i < doc_end_line {
        let raw = lines[i].raw;
        if is_blank_or_comment(raw) {
            i += 1;
            continue;
        }
        if is_root && raw.trim() == "..." {
            doc_end_line = i;
            break;
        }
        let indent = leading_spaces(raw)?;
        if let Some(min_i) = block_scalar_min_indent {
            if indent >= min_i {
                if let Some(last) = entries.last_mut() {
                    last.last_content_line = i;
                }
                i += 1;
                continue;
            }
            block_scalar_min_indent = None;
        }
        if indent < map_indent {
            break;
        }
        if indent > map_indent {
            let last = entries.last_mut()?;
            last.last_content_line = i;
            i += 1;
            continue;
        }

        // At `map_indent`: must be a mapping key (not sequence `- ` or flow).
        let after_indent = &raw[indent..];
        let (key, inline_rest) = parse_yaml_key(after_indent)?;
        let rest_trimmed = inline_rest.trim_start_matches(' ');
        if rest_trimmed.starts_with('|') || rest_trimmed.starts_with('>') {
            block_scalar_min_indent = Some(indent + 1);
        }
        entries.push(YamlEntry {
            key,
            key_line: i,
            last_content_line: i,
            inline_rest,
        });
        i += 1;
    }

    Some((map_indent, entries, doc_end_line))
}

fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn format_yaml_block(
    key: &str,
    value: &impl Serialize,
    indent: usize,
    eol: &str,
) -> Option<String> {
    let serialized = serde_yaml::to_string(value).ok()?;
    let pad = " ".repeat(indent);
    let child_pad = " ".repeat(indent + 2);
    let mut out = format!("{pad}{key}:{eol}");
    for line in serialized.lines() {
        if line == "---" {
            continue;
        }
        if line.is_empty() {
            out.push_str(eol);
        } else {
            out.push_str(&child_pad);
            out.push_str(line);
            out.push_str(eol);
        }
    }
    Some(out)
}

fn replace_entry_span(
    text: &str,
    lines: &[YamlLine<'_>],
    entry: &YamlEntry<'_>,
    replacement: &str,
) -> String {
    let start = lines[entry.key_line].start;
    let end = lines[entry.last_content_line].end;
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..start]);
    // Trim trailing newline on replacement if the original last content line had no trailing newline.
    if lines[entry.last_content_line].content_end == lines[entry.last_content_line].end {
        out.push_str(replacement.trim_end_matches(['\r', '\n']));
    } else {
        out.push_str(replacement);
    }
    out.push_str(&text[end..]);
    out
}

fn strip_root_entry(text: &str, key: &str) -> String {
    let lines = split_yaml_lines(text);
    let Some((_, entries, _)) = find_mapping_entries(&lines, 0, lines.len(), true) else {
        return text.to_string();
    };
    let Some(entry) = entries.iter().find(|e| e.key == key) else {
        return text.to_string();
    };
    let start = lines[entry.key_line].start;
    let end = lines[entry.last_content_line].end;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    out.push_str(&text[end..]);
    out
}

fn patch_selection_yaml(text: &str, selection: &Selection) -> Option<String> {
    let text_owned = strip_root_entry(text, "computers");
    let text = text_owned.as_str();
    let eol = detect_eol(text);
    let block = format_yaml_block("selection", selection, 0, eol)?;
    if text.trim().is_empty() {
        return Some(format!("version: 1{eol}{block}"));
    }
    let lines = split_yaml_lines(text);
    let (map_indent, entries, doc_end_line) = find_mapping_entries(&lines, 0, lines.len(), true)?;
    if map_indent != 0 {
        return None;
    }
    if let Some(entry) = entries.iter().find(|e| e.key == "selection") {
        return Some(replace_entry_span(text, &lines, entry, &block));
    }
    if entries.is_empty() {
        // Comments/header only; insert before `...` or at end.
        let insert_at = if doc_end_line < lines.len() {
            lines[doc_end_line].start
        } else {
            text.len()
        };
        let mut out = String::with_capacity(text.len() + block.len() + 16);
        out.push_str(&text[..insert_at]);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(&format!("version: 1{eol}{block}"));
        out.push_str(&text[insert_at..]);
        return Some(out);
    }
    let last = entries.last()?;
    let insert_at = lines[last.last_content_line].end;
    let mut out = String::with_capacity(text.len() + block.len() + 4);
    out.push_str(&text[..insert_at]);
    if lines[last.last_content_line].content_end == lines[last.last_content_line].end {
        out.push_str(eol);
    }
    out.push_str(&block);
    out.push_str(&text[insert_at..]);
    Some(out)
}

fn inline_value_has_content(inline_rest: &str) -> bool {
    let trimmed = inline_rest.trim_start_matches([' ', '\t']);
    !trimmed.is_empty() && !trimmed.starts_with('#')
}

fn patch_mcp_enabled_yaml(text: &str, id: &str, enabled: bool, mcp: &Mcp) -> Option<String> {
    let text_owned = strip_root_entry(text, "computers");
    let text = text_owned.as_str();
    let eol = detect_eol(text);
    let lines = split_yaml_lines(text);
    let (_, root_entries, _) = find_mapping_entries(&lines, 0, lines.len(), true)?;
    let mcp_entry = root_entries.iter().find(|e| e.key == "mcp")?;
    if inline_value_has_content(mcp_entry.inline_rest) {
        let block = format_yaml_block("mcp", mcp, 0, eol)?;
        return Some(replace_entry_span(text, &lines, mcp_entry, &block));
    }

    let (mcp_indent, mcp_entries, _) = find_mapping_entries(
        &lines,
        mcp_entry.key_line + 1,
        mcp_entry.last_content_line + 1,
        false,
    )?;
    if mcp_indent == 0 {
        return None;
    }

    let Some(servers_entry) = mcp_entries.iter().find(|e| e.key == "servers") else {
        // Legacy unsectioned `mcp:` map -> rewrite only the `mcp` section as sectioned.
        let block = format_yaml_block("mcp", mcp, 0, eol)?;
        return Some(replace_entry_span(text, &lines, mcp_entry, &block));
    };
    if inline_value_has_content(servers_entry.inline_rest) {
        let block = format_yaml_block("servers", &mcp.servers, mcp_indent, eol)?;
        return Some(replace_entry_span(text, &lines, servers_entry, &block));
    }

    let (servers_indent, server_entries, _) = find_mapping_entries(
        &lines,
        servers_entry.key_line + 1,
        servers_entry.last_content_line + 1,
        false,
    )?;
    let server_entry = server_entries.iter().find(|e| e.key == id)?;
    if inline_value_has_content(server_entry.inline_rest) {
        let server = mcp.servers.get(id)?;
        let key_slice = lines[server_entry.key_line].raw[servers_indent..]
            .split(':')
            .next()?;
        let block = format_yaml_block(key_slice, server, servers_indent, eol)?;
        return Some(replace_entry_span(text, &lines, server_entry, &block));
    }

    let (child_indent, child_entries, _) = find_mapping_entries(
        &lines,
        server_entry.key_line + 1,
        server_entry.last_content_line + 1,
        false,
    )?;
    let val_str = if enabled { "true" } else { "false" };
    if let Some(enabled_entry) = child_entries.iter().find(|e| e.key == "enabled") {
        let line = &lines[enabled_entry.key_line];
        let colon_offset = line.raw.len() - enabled_entry.inline_rest.len();
        let ws_len = enabled_entry.inline_rest.len().saturating_sub(
            enabled_entry
                .inline_rest
                .trim_start_matches([' ', '\t'])
                .len(),
        );
        let val_start = line.start + colon_offset + ws_len;
        let after_ws = &enabled_entry.inline_rest[ws_len..];
        let token_len = after_ws.find([' ', '\t', '#']).unwrap_or(after_ws.len());
        let val_end = val_start + token_len;
        let mut out = String::with_capacity(text.len() + 8);
        out.push_str(&text[..val_start]);
        out.push_str(val_str);
        out.push_str(&text[val_end..]);
        return Some(out);
    }

    let field_indent = if child_entries.is_empty() {
        servers_indent + 2
    } else {
        child_indent
    };
    let insert_at = lines[server_entry.key_line].end;
    let pad = " ".repeat(field_indent);
    let mut out = String::with_capacity(text.len() + field_indent + 16);
    out.push_str(&text[..insert_at]);
    if lines[server_entry.key_line].content_end == lines[server_entry.key_line].end {
        out.push_str(eol);
    }
    out.push_str(&format!("{pad}enabled: {val_str}{eol}"));
    out.push_str(&text[insert_at..]);
    Some(out)
}

/// `text` with MCP server `id` as `config` has it: replaced, removed or
/// added, touching no other entry. The `mcp` section is rewritten whole only
/// when its shape leaves no single entry to change.
fn patch_mcp_server_yaml(text: &str, id: &str, config: &Config) -> Option<String> {
    let mcp = &config.mcp;
    let text_owned = strip_root_entry(text, "computers");
    let text = text_owned.as_str();
    let eol = detect_eol(text);
    let lines = split_yaml_lines(text);
    let (root_indent, root_entries, doc_end_line) =
        find_mapping_entries(&lines, 0, lines.len(), true)?;
    if root_indent != 0 {
        return None;
    }
    let Some(mcp_entry) = root_entries.iter().find(|e| e.key == "mcp") else {
        let block = format_yaml_block("mcp", mcp, 0, eol)?;
        if root_entries.is_empty() {
            let insert_at = if doc_end_line < lines.len() {
                lines[doc_end_line].start
            } else {
                text.len()
            };
            let mut out = String::with_capacity(text.len() + block.len() + 16);
            out.push_str(&text[..insert_at]);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(eol);
            }
            out.push_str(&format!("version: 1{eol}{block}"));
            out.push_str(&text[insert_at..]);
            return Some(out);
        }
        let last = root_entries.last()?;
        return Some(insert_after(
            text,
            &lines,
            last.last_content_line,
            &block,
            eol,
        ));
    };
    let whole = || {
        let block = format_yaml_block("mcp", mcp, 0, eol)?;
        Some(replace_entry_span(text, &lines, mcp_entry, &block))
    };
    if inline_value_has_content(mcp_entry.inline_rest) {
        return whole();
    }
    let (mcp_indent, mcp_entries, _) = find_mapping_entries(
        &lines,
        mcp_entry.key_line + 1,
        mcp_entry.last_content_line + 1,
        false,
    )?;
    let Some(servers_entry) = mcp_entries.iter().find(|e| e.key == "servers") else {
        return whole();
    };
    if mcp_indent == 0 {
        return whole();
    }
    let servers_block = || {
        let block = format_yaml_block("servers", &mcp.servers, mcp_indent, eol)?;
        Some(replace_entry_span(text, &lines, servers_entry, &block))
    };
    if inline_value_has_content(servers_entry.inline_rest) || mcp.servers.is_empty() {
        return servers_block();
    }
    let (servers_indent, server_entries, _) = find_mapping_entries(
        &lines,
        servers_entry.key_line + 1,
        servers_entry.last_content_line + 1,
        false,
    )?;
    if server_entries.is_empty() || servers_indent <= mcp_indent {
        return servers_block();
    }
    let key = serde_yaml::to_string(id).ok()?;
    let key = key.trim_end();
    let existing = server_entries.iter().find(|e| e.key == id);
    match (existing, mcp.servers.get(id)) {
        (Some(entry), Some(server)) => {
            let block = format_yaml_block(key, server, servers_indent, eol)?;
            Some(replace_entry_span(text, &lines, entry, &block))
        }
        (Some(entry), None) => {
            let start = lines[entry.key_line].start;
            let end = lines[entry.last_content_line].end;
            Some(format!("{}{}", &text[..start], &text[end..]))
        }
        (None, Some(server)) => {
            let block = format_yaml_block(key, server, servers_indent, eol)?;
            let last = server_entries.last()?;
            Some(insert_after(
                text,
                &lines,
                last.last_content_line,
                &block,
                eol,
            ))
        }
        (None, None) => Some(text.to_string()),
    }
}

/// `text` with `block` inserted after line `line`.
fn insert_after(text: &str, lines: &[YamlLine<'_>], line: usize, block: &str, eol: &str) -> String {
    let insert_at = lines[line].end;
    let mut out = String::with_capacity(text.len() + block.len() + 4);
    out.push_str(&text[..insert_at]);
    if lines[line].content_end == lines[line].end {
        out.push_str(eol);
    }
    out.push_str(block);
    out.push_str(&text[insert_at..]);
    out
}

/// `text` with the scalar `section.key` set to `value` (already YAML),
/// keeping a comment after the old value. `None` where the section is
/// written inline, which the caller then saves whole.
fn patch_yaml_scalar(text: &str, section: &str, key: &str, value: &str) -> Option<String> {
    let eol = detect_eol(text);
    let lines = split_yaml_lines(text);
    let (root_indent, root_entries, doc_end_line) =
        find_mapping_entries(&lines, 0, lines.len(), true)?;
    if root_indent != 0 {
        return None;
    }
    let Some(section_entry) = root_entries.iter().find(|e| e.key == section) else {
        let block = format!("{section}:{eol}  {key}: {value}{eol}");
        if root_entries.is_empty() {
            let insert_at = if doc_end_line < lines.len() {
                lines[doc_end_line].start
            } else {
                text.len()
            };
            let mut out = String::with_capacity(text.len() + block.len() + 16);
            out.push_str(&text[..insert_at]);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(eol);
            }
            out.push_str(&format!("version: 1{eol}{block}"));
            out.push_str(&text[insert_at..]);
            return Some(out);
        }
        let last = root_entries.last()?;
        return Some(insert_after(
            text,
            &lines,
            last.last_content_line,
            &block,
            eol,
        ));
    };
    if inline_value_has_content(section_entry.inline_rest) {
        return None;
    }
    let (child_indent, children, _) = find_mapping_entries(
        &lines,
        section_entry.key_line + 1,
        section_entry.last_content_line + 1,
        false,
    )?;
    if let Some(entry) = children.iter().find(|e| e.key == key) {
        if !inline_value_has_content(entry.inline_rest) || entry.last_content_line != entry.key_line
        {
            return None;
        }
        let line = &lines[entry.key_line];
        let colon_offset = line.raw.len() - entry.inline_rest.len();
        let rest = entry.inline_rest;
        let ws_len = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let after_ws = &rest[ws_len..];
        let token_len = after_ws.find([' ', '\t', '#']).unwrap_or(after_ws.len());
        let start = line.start + colon_offset + ws_len;
        let end = start + token_len;
        return Some(format!("{}{value}{}", &text[..start], &text[end..]));
    }
    let indent = if children.is_empty() { 2 } else { child_indent };
    let pad = " ".repeat(indent);
    Some(insert_after(
        text,
        &lines,
        section_entry.key_line,
        &format!("{pad}{key}: {value}{eol}"),
        eol,
    ))
}

/// `a: {b: {c: value}}` in block style, `indent` spaces in.
fn nested_yaml(keys: &[&str], value: &str, indent: usize, eol: &str) -> String {
    let mut out = String::new();
    for (depth, key) in keys.iter().enumerate() {
        let pad = " ".repeat(indent + 2 * depth);
        let value = if depth + 1 == keys.len() {
            format!(" {value}")
        } else {
            String::new()
        };
        out.push_str(&format!("{pad}{key}:{value}{eol}"));
    }
    out
}

/// `text` with the scalar at the path `keys` set to `value` (already YAML),
/// adding what is missing of the path and touching no other line. Unlike
/// [`patch_yaml_scalar`] it goes deeper and adds at a mapping's end. `None` where
/// a mapping on the path is written inline or the old value is no plain scalar.
fn patch_nested_yaml(text: &str, keys: &[&str], value: &str) -> Option<String> {
    let eol = detect_eol(text);
    let lines = split_yaml_lines(text);
    let (root_indent, mut entries, _) = find_mapping_entries(&lines, 0, lines.len(), true)?;
    if root_indent != 0 {
        return None;
    }
    let mut indent = 0;
    // Where a new entry of the mapping at this depth goes.
    let mut last = entries.last().map(|entry| entry.last_content_line);
    for (depth, key) in keys.iter().enumerate() {
        let rest = &keys[depth..];
        let Some(entry) = entries.iter().find(|entry| entry.key == *key) else {
            let Some(last) = last else {
                // Nothing but comments.
                let mut out = text.to_string();
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push_str(eol);
                }
                out.push_str(&format!("version: 1{eol}"));
                out.push_str(&nested_yaml(rest, value, 0, eol));
                return Some(out);
            };
            let block = nested_yaml(rest, value, indent, eol);
            return Some(insert_after(text, &lines, last, &block, eol));
        };
        let line = &lines[entry.key_line];
        if depth + 1 == keys.len() {
            if entry.last_content_line != entry.key_line {
                return None;
            }
            // Keep a comment after the value; what is no plain or quoted
            // scalar fails the caller's comparison.
            let start = line.start + line.raw.len() - entry.inline_rest.len();
            let old = entry.inline_rest;
            let end = old.find(" #").unwrap_or(old.trim_end().len());
            return Some(format!(
                "{} {value}{}",
                &text[..start],
                &text[start + end..]
            ));
        }
        if matches!(entry.inline_rest.trim(), "{}" | "null" | "~") {
            let block = nested_yaml(rest, value, indent, eol);
            return Some(replace_entry_span(text, &lines, entry, &block));
        }
        if inline_value_has_content(entry.inline_rest) {
            return None;
        }
        let (first, end) = (entry.key_line + 1, entry.last_content_line + 1);
        let (child_indent, children, _) = find_mapping_entries(&lines, first, end, false)?;
        last = Some(entry.last_content_line);
        indent = if children.is_empty() {
            indent + 2
        } else {
            child_indent
        };
        entries = children;
    }
    None
}

fn save_config(path: &Path, config: &Config) -> Result<()> {
    write_private(path, serde_yaml::to_string(config)?.as_bytes())
}

/// Atomically replace `path` (following symlinks to their target) with an owner-only file.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    stage_private(path, bytes)?.replace()
}

/// A written file beside the one it is to replace.
struct Staged {
    file: tempfile::NamedTempFile,
    target: PathBuf,
}

/// A failed sync cannot undo a successful rename. Callers must not treat
/// this as a validation error and tell a person that nothing was written.
#[derive(Debug)]
pub struct Replaced(PathBuf);

impl fmt::Display for Replaced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} replaced, but durability is uncertain",
            self.0.display()
        )
    }
}

impl Staged {
    fn replace(self) -> Result<()> {
        self.file.persist(&self.target)?;
        sync_parent(self.target.parent().unwrap_or_else(|| Path::new(".")))
            .context(Replaced(self.target))
    }
}

fn stage_private(path: &Path, bytes: &[u8]) -> Result<Staged> {
    let target = bruh_core::resolve_write_target(path)
        .with_context(|| format!("resolve {}", path.display()))?;
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(Staged { file, target })
}

#[cfg(unix)]
fn sync_parent(parent: &Path) -> Result<()> {
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent(_parent: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
#[path = "examples.rs"]
mod examples;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_skills_default_to_project_only_and_are_saved_only_when_changed() {
        let defaults = Config::default();
        assert!(defaults.skills.claude.project);
        assert!(!defaults.skills.claude.home);
        assert!(defaults.sections().contains(&"skills"));
        for (yaml, project, home) in [
            ("version: 1\n", true, false),
            ("skills: {claude: {home: on}}\n", true, true),
            ("skills: {claude: {project: off}}\n", false, false),
            (
                "skills: {claude: {project: false, home: true}}\n",
                false,
                true,
            ),
        ] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.skills.claude.project, project, "{yaml}");
            assert_eq!(config.skills.claude.home, home, "{yaml}");
        }
        assert!(serde_yaml::from_str::<Config>("skills: {claude: {home: maybe}}\n").is_err());
        assert!(serde_yaml::from_str::<Config>("skills: {claude: {user: on}}\n").is_err());
        let saved = serde_yaml::to_string(&defaults).unwrap();
        assert!(!saved.contains("skills"), "{saved}");
        let mut opted = Config::default();
        opted.skills.claude.home = true;
        let saved = serde_yaml::to_string(&opted).unwrap();
        let back: Config = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(back.skills, opted.skills, "{saved}");
    }

    #[test]
    fn prompt_integrity_is_a_switch_off_by_default_and_saved_only_when_set() {
        assert!(!Config::default().prompt.integrity);
        assert!(Config::default().sections().contains(&"prompt"));
        for (yaml, on) in [
            ("prompt: {integrity: on}\n", true),
            ("prompt: {integrity: true}\n", true),
            ("prompt: {integrity: off}\n", false),
            ("version: 1\n", false),
        ] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.prompt.integrity, on, "{yaml}");
        }
        assert!(serde_yaml::from_str::<Config>("prompt: {integrity: maybe}\n").is_err());
        assert!(serde_yaml::from_str::<Config>("prompt: {unknown: on}\n").is_err());
        let saved = serde_yaml::to_string(&Config::default()).unwrap();
        assert!(!saved.contains("prompt"), "{saved}");
    }

    #[test]
    fn compaction_strategy_defaults_and_explicit_selection_survive_saves() {
        use bruh_core::compaction::StrategyName;
        assert_eq!(Config::default().compaction.strategy, StrategyName::Summary);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "compaction: {strategy: chunked, strategies: {chunked: {structured_output: true}}, \
             checkpoint: {tail: null}, trigger_tokens: 366000, \
             overrides: [{provider: {type: anthropic}, model: example-model, trigger_percent: 50, \
             strategy: mask, strategies: {mask: {fallback: null}}}]}\n",
        )
        .unwrap();
        let before = load(&path).unwrap().compaction;
        before.validate().unwrap();
        assert_eq!(before.strategy, StrategyName::Chunked);
        assert!(before.strategies.chunked.unwrap().structured_output);
        assert_eq!(before.checkpoint.tail, Some(None));
        assert_eq!(before.trigger_tokens, Some(366_000));
        assert_eq!(before.overrides[0].strategy, Some(StrategyName::Mask));
        assert_eq!(before.overrides[0].strategies.mask.unwrap().fallback, None);
        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().compaction, before);
        assert_eq!(
            decode_yaml(
                &serde_yaml::to_string(&load(&path).unwrap())
                    .unwrap()
                    .into_bytes()
            )
            .unwrap()
            .compaction,
            before
        );
        let error = decode_yaml(b"compaction: {strategy: typo}").unwrap_err();
        assert!(
            error.contains("summary") && error.contains("chunked") && error.contains("mask"),
            "{error}"
        );
    }

    #[test]
    fn moved_keys_are_rejected_with_their_replacement_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        for (yaml, old, new) in [
            (
                "tools: {read_max_bytes: 4096}",
                "tools.read_max_bytes",
                "tools.read.max_bytes",
            ),
            (
                "tools: {one_shot_background_wait_secs: 1}",
                "tools.one_shot_background_wait_secs",
                "tools.one_shot.background_wait_secs",
            ),
            (
                "retry: {initial_backoff_ms: 20}",
                "retry.initial_backoff_ms",
                "retry.backoff.initial_ms",
            ),
            (
                "retry: {max_backoff_ms: 20}",
                "retry.max_backoff_ms",
                "retry.backoff.max_ms",
            ),
            (
                "script: {wall_time_ms: 100}",
                "script.wall_time_ms",
                "script.execution.foreground.wall_time_ms",
            ),
            (
                "script: {background_wall_time_ms: 100}",
                "script.background_wall_time_ms",
                "script.execution.background.wall_time_ms",
            ),
            (
                "speech: {source: microphone}",
                "speech.source",
                "speech.capture.terminal.source",
            ),
            (
                "compaction: {engine: default}",
                "compaction.engine",
                "compaction.strategy",
            ),
            (
                "compaction: {prompt: checkpoint}",
                "compaction.prompt",
                "compaction.strategies.summary.prompt",
            ),
            (
                "compaction: {strategy: chunked, structured_output: true}",
                "compaction.structured_output",
                "compaction.strategies.chunked.structured_output",
            ),
            (
                "compaction: {strategy: mask, summary_chars: 1000}",
                "compaction.summary_chars",
                "compaction.strategies.mask.fallback.summary.chars",
            ),
            (
                "compaction: {mask: true}",
                "compaction.mask",
                "compaction.strategies.mask.fallback",
            ),
            (
                "compaction: {mask_min_freed_percent: 60}",
                "compaction.mask_min_freed_percent",
                "compaction.strategies.mask.min_freed_percent",
            ),
            (
                "compaction: {strategy: chunked, strategies: {mask: {min_freed_percent: 60}}, overrides: [{provider: {type: anthropic}, mask: true}]}",
                "compaction.overrides[0].mask",
                "compaction.overrides[0].strategies.mask.min_freed_percent",
            ),
            (
                "compaction: {strategy: mask, strategies: {mask: {fallback: {strategy: chunked}}}, overrides: [{provider: {type: anthropic}, mask_min_freed_percent: 60}]}",
                "compaction.overrides[0].mask_min_freed_percent",
                "compaction.overrides[0].strategies.mask.fallback",
            ),
            (
                "compaction: {checkpoint: {reattach: {bytes: 4000, file_bytes: 512}}, overrides: [{provider: {type: anthropic}, reattach_bytes: 8192}]}",
                "compaction.overrides[0].reattach_bytes",
                "compaction.overrides[0].checkpoint.reattach.file_bytes",
            ),
            (
                "compaction: {checkpoint: {tail: {items: 20, bytes: 100}}, overrides: [{provider: {type: anthropic}, tail_bytes: 10}]}",
                "compaction.overrides[0].tail_bytes",
                "compaction.overrides[0].checkpoint.tail.items",
            ),
            (
                "compaction: {tail_bytes: 1000}",
                "compaction.tail_bytes",
                "compaction.checkpoint.tail.bytes",
            ),
            (
                "compaction: {reattach_bytes: 2048}",
                "compaction.reattach_bytes",
                "compaction.checkpoint.reattach.bytes",
            ),
            (
                "compaction: {reattach_file_bytes: 2048}",
                "compaction.reattach_file_bytes",
                "compaction.checkpoint.reattach.file_bytes",
            ),
            (
                "compaction: {file_ledger: true}",
                "compaction.file_ledger",
                "compaction.checkpoint.file_ledger",
            ),
            (
                "compaction: {transcript: false}",
                "compaction.transcript",
                "compaction.checkpoint.transcript",
            ),
            (
                "compaction: {overrides: [{provider: {type: anthropic}, tail_items: 10}]}",
                "compaction.overrides[0].tail_items",
                "compaction.overrides[0].checkpoint.tail.items",
            ),
        ] {
            std::fs::write(&path, yaml).unwrap();
            let error = load(&path).unwrap_err().to_string();
            assert!(error.contains(old) && error.contains(new), "{error}");
            if old.starts_with("compaction.") {
                assert!(
                    error.contains("whole blocks")
                        && error.contains("including inherited values")
                        && error.contains("https://github.com/birdayz/bruh/blob/main/docs/specs/plugins.md#migrating-from-flat-compaction-options"),
                    "{error}"
                );
            }
        }
        std::fs::write(&path, "compaction: {checkpoint: {reattach: {bytes: 4096}}, overrides: [{provider: {type: anthropic}, reattach_bytes: 0}]}").unwrap();
        let error = load(&path).unwrap_err().to_string();
        assert!(
            error.contains("Keep reattachment off in this scope")
                && error.contains("compaction.overrides[0].checkpoint.reattach.bytes"),
            "{error}"
        );

        for (setting, destinations) in [
            (
                "engine: chunked",
                &["strategy", "strategies.mask.fallback.strategy"][..],
            ),
            (
                "mask: true",
                &[
                    "strategy",
                    "strategies.mask.min_freed_percent",
                    "strategies.mask.fallback",
                ],
            ),
            (
                "mask_min_freed_percent: 60",
                &[
                    "strategies.mask.min_freed_percent",
                    "strategies.mask.fallback",
                ],
            ),
            (
                "prompt: checkpoint",
                &[
                    "strategies.summary.prompt",
                    "strategies.chunked.prompt",
                    "strategies.mask.fallback.summary.prompt",
                ],
            ),
            (
                "summary_chars: 1000",
                &[
                    "strategies.summary.chars",
                    "strategies.chunked.chars",
                    "strategies.mask.fallback.summary.chars",
                ],
            ),
            (
                "structured_output: true",
                &[
                    "strategies.summary.structured_output",
                    "strategies.chunked.structured_output",
                    "strategies.mask.fallback.summary.structured_output",
                ],
            ),
            (
                "reattach_file_bytes: 512",
                &[
                    "checkpoint.reattach.file_bytes",
                    "checkpoint.reattach.bytes",
                ],
            ),
            (
                "tail_items: 10",
                &["checkpoint.tail.items", "checkpoint.tail.bytes"],
            ),
        ] {
            std::fs::write(&path, format!("compaction: {{{setting}}}")).unwrap();
            let error = load(&path).unwrap_err().to_string();
            for destination in destinations {
                assert!(
                    error.contains(&format!("`compaction.{destination}`")),
                    "{error}"
                );
            }
        }
        for key in [
            "transcript",
            "file_ledger",
            "mask",
            "tail_items",
            "reattach_bytes",
        ] {
            std::fs::write(&path, format!("compaction: {{overrides: [{{provider: {{type: anthropic}}, {key}: null, trigger_tokens: 80000}}]}}")).unwrap();
            let error = load(&path).unwrap_err().to_string();
            assert!(
                error.contains(&format!("compaction.overrides[0].{key}"))
                    && error.contains("remove it without adding a replacement"),
                "{error}"
            );
        }
        assert!(
            decode_yaml(b"compaction: {strategy: mask, checkpoint: {tail: {typo: 1}}}").is_err()
        );
        assert!(decode_yaml(b"compaction: {overrides: [{model: m}]}").is_err());
    }

    #[test]
    fn agent_settings_default_to_fifty_and_survive_selection_saves() {
        assert_eq!(AgentSettings::default().max_live, 50);
        for yaml in ["version: 1\n", "agents: {}\n"] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.agents.max_live, 50);
            assert!(config.sections().contains(&"agents"));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "agents: {max_live: 75}\n").unwrap();
        let config = validate(load(&path).unwrap(), &ConfigOrigin::rooted(dir.path())).unwrap();
        assert_eq!(config.agents.max_live, 75);
        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().agents, config.agents);
    }

    #[test]
    fn agent_settings_require_a_positive_integer_and_known_fields() {
        for settings in [
            "max_live: 0",
            "max_live: -1",
            "max_live: 1.5",
            "max_live: true",
            "max_live: '50'",
            "max_live: null",
            "max_lvie: 50",
        ] {
            let yaml = format!("agents: {{{settings}}}\n");
            let result = serde_yaml::from_str::<Config>(&yaml)
                .map_err(anyhow::Error::from)
                .and_then(|config| validate(config, &ConfigOrigin::detached()).map_err(Into::into));
            assert!(
                result.is_err(),
                "accepted invalid agent settings: {settings}"
            );
        }
        let minimum: Config = serde_yaml::from_str("agents: {max_live: 1}\n").unwrap();
        assert!(validate(minimum, &ConfigOrigin::detached()).is_ok());
    }

    #[test]
    fn script_settings_default_and_survive_selection_saves() {
        for yaml in ["version: 1\n", "script: {}\n", "script: {source: {}}\n"] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.script.source, bruh_script::SourceLimits::default());
            assert!(config.sections().contains(&"script"));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "script:\n  source:\n    bytes: 512\n    modules: 16\n    total_bytes: 4096\n    characters: 256\n    lexical_units: 128\n    delimiter_depth: 16\n",
        )
        .unwrap();
        let config = validate(load(&path).unwrap(), &ConfigOrigin::rooted(dir.path())).unwrap();
        assert_eq!(
            config.script.source,
            bruh_script::SourceLimits {
                bytes: 512,
                modules: 16,
                total_bytes: 4096,
                characters: 256,
                lexical_units: 128,
                delimiter_depth: 16,
            }
        );
        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().script, config.script);
        let partial: Config =
            serde_yaml::from_str("script: {source: {lexical_units: 128}}\n").unwrap();
        assert_eq!(
            partial.script.source,
            bruh_script::SourceLimits {
                lexical_units: 128,
                ..Default::default()
            }
        );
    }

    #[test]
    fn script_settings_require_positive_integers_and_known_fields() {
        for field in [
            "bytes",
            "modules",
            "total_bytes",
            "characters",
            "lexical_units",
            "delimiter_depth",
        ] {
            for value in ["0", "-1", "1.5", "true", "'50'", "null"] {
                let yaml = format!("script: {{source: {{{field}: {value}}}}}\n");
                let result = serde_yaml::from_str::<Config>(&yaml)
                    .map_err(anyhow::Error::from)
                    .and_then(|config| {
                        validate(config, &ConfigOrigin::detached()).map_err(Into::into)
                    });
                assert!(result.is_err(), "accepted invalid script settings: {yaml}");
            }
        }
        for path in [
            "  execution:\n    foreground:\n      wall_time_ms",
            "  execution:\n    background:\n      wall_time_ms",
            "  heap_bytes",
            "  result_bytes",
            "  max_calls",
        ] {
            for value in ["0", "-1", "1.5", "true", "'50'", "null"] {
                let yaml = format!("script:\n{path}: {value}\n");
                let result = serde_yaml::from_str::<Config>(&yaml)
                    .map_err(anyhow::Error::from)
                    .and_then(|config| {
                        validate(config, &ConfigOrigin::detached()).map_err(Into::into)
                    });
                assert!(result.is_err(), "accepted invalid script settings: {yaml}");
            }
        }
        for yaml in [
            "script: {unknown: true}",
            "script: {source: {unknown: 1}}",
            "script: {source: null}",
            "script: {execution: {unknown: {wall_time_ms: 5}}}",
            "script: {execution: {foreground: {unknown: 5}}}",
            "script: {execution: {background: null}}",
        ] {
            assert!(serde_yaml::from_str::<Config>(yaml).is_err(), "{yaml}");
        }
    }

    #[test]
    fn tool_modes_select_exposure_without_removing_capabilities() {
        use bruh_core::tool::ExposurePolicy;

        let defaults = Config::default();
        assert_eq!(defaults.tools.mode, ToolMode::Script);
        assert_eq!(
            defaults.tools.exposure_policy(),
            ExposurePolicy::DirectOnly(["script"].into_iter().map(String::from).collect())
        );
        let standard: Config = serde_yaml::from_str("tools: {mode: standard}\n").unwrap();
        assert_eq!(standard.tools.exposure_policy(), ExposurePolicy::Source);
        assert!(
            serde_yaml::to_string(&standard)
                .unwrap()
                .contains("mode: standard")
        );
        assert!(defaults.sections().contains(&"tools"));
        assert!(!serde_yaml::to_string(&defaults).unwrap().contains("tools:"));
        let minimal: Config = serde_yaml::from_str("tools: {mode: minimal}\n").unwrap();
        assert_eq!(
            minimal.tools.exposure_policy(),
            ExposurePolicy::DirectOnly(
                ["bash", "write", "read", "edit", "tasks", "script"]
                    .into_iter()
                    .map(String::from)
                    .collect()
            )
        );
        let saved = serde_yaml::to_string(&minimal).unwrap();
        assert!(saved.contains("mode: minimal"), "{saved}");
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), minimal);
        let script_only: Config = serde_yaml::from_str("tools: {mode: script}\n").unwrap();
        assert_eq!(script_only.tools.mode, ToolMode::Script,);
        assert_eq!(
            script_only.tools.exposure_policy(),
            ExposurePolicy::DirectOnly(["script"].into_iter().map(String::from).collect())
        );
        // Script is the default, so a config that names it saves without a tools section.
        let saved_script = serde_yaml::to_string(&script_only).unwrap();
        assert!(!saved_script.contains("tools:"), "{saved_script}");
        assert_eq!(defaults.tools.read.max_bytes, 150_000);
        assert_eq!(defaults.tools.one_shot.background_wait_secs, None);
        assert_eq!(
            defaults.tools.edit.strategy,
            bruh_core::tools::EditStrategy::ExactFeedback
        );
        assert_eq!(
            defaults.tools.write.existing,
            bruh_core::tools::WriteExisting::Warn
        );
        let exact: Config =
            serde_yaml::from_str("tools: {edit: {strategy: exact}, write: {existing: allow}}\n")
                .unwrap();
        let builtins = exact.tools.tool_settings().builtins;
        assert_eq!(builtins.edit, bruh_core::tools::EditStrategy::Exact);
        assert_eq!(builtins.write, bruh_core::tools::WriteExisting::Allow);
        let saved = serde_yaml::to_string(&exact).unwrap();
        assert!(saved.contains("strategy: exact"), "{saved}");
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), exact);
        for invalid in [
            "tools: {edit: {strategy: fuzzy}}",
            "tools: {edit: {mode: exact}}",
            "tools: {write: {existing: deny}}",
        ] {
            assert!(
                serde_yaml::from_str::<Config>(invalid).is_err(),
                "{invalid}"
            );
        }
        // tools.script.text: on by default, on/off or a boolean; only an
        // opt-out is saved.
        assert!(defaults.tools.tool_settings().builtins.script_text);
        assert_eq!(
            defaults.tools.tool_settings().builtins,
            bruh_core::tool::BuiltinSettings::default()
        );
        for (yaml, text) in [
            ("tools: {script: {text: on}}\n", true),
            ("tools: {script: {text: true}}\n", true),
            ("tools: {script: {text: off}}\n", false),
        ] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(
                config.tools.tool_settings().builtins.script_text,
                text,
                "{yaml}"
            );
            let saved = serde_yaml::to_string(&config).unwrap();
            assert_eq!(saved.contains("text: off"), !text, "{saved}");
            assert_eq!(saved.contains("tools:"), !text, "{saved}");
            assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), config);
        }
        for invalid in [
            "tools: {script: {text: maybe}}",
            "tools: {script: {texts: on}}",
            "tools: {script: {text_hint: on}}",
            "tools: {script: {text: 1}}",
        ] {
            assert!(
                serde_yaml::from_str::<Config>(invalid).is_err(),
                "{invalid}"
            );
        }
        let read: Config = serde_yaml::from_str("tools: {read: {max_bytes: 400000}}\n").unwrap();
        assert_eq!(read.tools.read.max_bytes, 400_000);
        assert_eq!(read.tools.tool_settings().builtins.read_max_bytes, 400_000);
        assert_eq!(read.tools.mode, ToolMode::Script);
        assert!(read.tools.validate().is_ok());
        let zero: Config = serde_yaml::from_str("tools: {read: {max_bytes: 0}}\n").unwrap();
        assert_eq!(
            zero.tools.validate().unwrap_err(),
            "tools.read.max_bytes must be positive"
        );
        let one_shot: Config =
            serde_yaml::from_str("tools: {one_shot: {background_wait_secs: 0}}\n").unwrap();
        assert_eq!(one_shot.tools.one_shot.background_wait_secs, Some(0));
        for config in [read, one_shot] {
            let saved = serde_yaml::to_string(&config).unwrap();
            assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), config);
        }
        assert_eq!(
            serde_yaml::from_str::<Config>(&saved_script).unwrap(),
            script_only
        );
        for yaml in [
            "tools: {mode: unknown}",
            "tools: {mode: true}",
            "tools: {mode: null}",
            "tools: {unknown: minimal}",
            "tools: {read: {unknown: 1}}",
            "tools: {one_shot: {unknown: 1}}",
            "tools: minimal",
        ] {
            assert!(serde_yaml::from_str::<Config>(yaml).is_err(), "{yaml}");
        }
    }

    #[test]
    fn feature_flags_default_on_and_reject_unknown_flags() {
        let config: Config = serde_yaml::from_str("version: 1\n").unwrap();
        assert!(config.featureflags.tools_mcp_only);
        assert!(config.sections().contains(&"featureflags"));
        let config: Config =
            serde_yaml::from_str("featureflags:\n  tools_mcp_only: false\n").unwrap();
        assert!(!config.featureflags.tools_mcp_only);
        for yaml in [
            "featureflags: {unknown: true}",
            "featureflags: {tools_mcp_only: maybe}",
        ] {
            assert!(serde_yaml::from_str::<Config>(yaml).is_err(), "{yaml}");
        }
        // A default section is not written back into a saved file.
        let saved = serde_yaml::to_string(&Config::default()).unwrap();
        assert!(!saved.contains("featureflags"), "{saved}");
    }

    #[test]
    fn script_time_budgets_default_and_select_interpreter_limits() {
        let defaults = bruh_script::Limits::default();
        let config: Config = serde_yaml::from_str("script: {}\n").unwrap();
        assert_eq!(config.script.limits().wall_time, defaults.wall_time);
        assert_eq!(
            config.script.limits().background_wall_time,
            std::time::Duration::from_secs(24 * 60 * 60)
        );
        assert_eq!(config.script.limits().heap_bytes, defaults.heap_bytes);
        assert_eq!(config.script.limits().result_bytes, 32 * 1024);
        assert_eq!(config.script.limits().max_calls, 100_000);
        let config: Config = serde_yaml::from_str(
            "script:\n  execution: {foreground: {wall_time_ms: 1500}, background: {wall_time_ms: 9000}}\n  cpu_time_ms: 250\n  heap_bytes: 65536\n  result_bytes: 4096\n  max_calls: 7\n",
        )
        .unwrap();
        let config = validate(config, &ConfigOrigin::detached()).unwrap();
        let limits = config.script.limits();
        assert_eq!(limits.wall_time, std::time::Duration::from_millis(1500));
        assert_eq!(
            limits.background_wall_time,
            std::time::Duration::from_millis(9000)
        );
        // The retired CPU budget is accepted and ignored.
        assert_eq!(config.script.cpu_time_ms, Some(250));
        assert_eq!(limits.result_bytes, 4096);
        assert_eq!(limits.max_calls, 7);
        assert_eq!(limits.source, bruh_script::SourceLimits::default());
        assert_eq!(limits.heap_bytes, 65536);
        let saved = serde_yaml::to_string(&config).unwrap();
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), config);
        let foreground: Config = serde_yaml::from_str(
            "script: {execution: {foreground: {wall_time_ms: 1500}, background: {}}}\n",
        )
        .unwrap();
        assert_eq!(
            foreground.script.limits().background_wall_time,
            defaults.background_wall_time
        );
    }

    #[test]
    fn speech_terminal_capture_is_scoped_and_round_trips() {
        let defaults = Config::default();
        assert!(defaults.speech.capture.terminal.source.is_empty());
        assert!(
            !serde_yaml::to_string(&defaults)
                .unwrap()
                .contains("speech:")
        );
        let config: Config =
            serde_yaml::from_str("speech: {capture: {terminal: {source: default-mic}}}\n").unwrap();
        assert_eq!(config.speech.capture.terminal.source, "default-mic");
        let saved = serde_yaml::to_string(&config).unwrap();
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), config);
        assert!(serde_yaml::from_str::<Config>(
            "speech: {capture: {browser: {source: default-mic}}}\n",
        )
        .is_err());
    }

    #[test]
    fn retry_settings_are_validated_and_survive_selection_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "retry:\n  max_retries: 5\n  backoff: {initial_ms: 250, max_ms: 4000}\n",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(
            config.retry.policy(),
            bruh_core::retry::RetryPolicy {
                max_retries: 5,
                initial_backoff_ms: 250,
                max_backoff_ms: 4000,
            }
        );
        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().retry, config.retry);
        for body in [
            "max_retries: 101",
            "max_retries: -1",
            "backoff: {initial_ms: 0}",
            "backoff: {initial_ms: 30001}",
            "backoff: {max_ms: 0}",
            "backoff: {max_ms: 300001}",
            "backoff: {unknown: 30001}",
            "max_retry: 3",
        ] {
            std::fs::write(&path, format!("retry: {{{body}}}\n")).unwrap();
            assert!(
                load(&path)
                    .and_then(|config| validate(config, &ConfigOrigin::rooted(dir.path()))
                        .map_err(Into::into))
                    .is_err(),
                "accepted invalid retry settings: {body}"
            );
        }
        std::fs::write(&path, "retry: {max_retries: 0}\n").unwrap();
        let retry = load(&path).unwrap().retry;
        assert_eq!(retry.max_retries, 0);
        assert_eq!(retry.backoff, RetryBackoffSettings::default());
        let partial: Config =
            serde_yaml::from_str("retry: {backoff: {initial_ms: 250}}\n").unwrap();
        assert_eq!(
            partial.retry.backoff.max_ms,
            RetryBackoffSettings::default().max_ms
        );
    }

    #[test]
    fn resize_scrollback_defaults_to_rebuild_and_preserve_round_trips() {
        let default: Config = serde_yaml::from_str("version: 1\n").unwrap();
        assert_eq!(default.tui.resize_scrollback, ResizeScrollback::Rebuild);
        assert!(!serde_yaml::to_string(&default).unwrap().contains("tui:"));
        let preserve: Config =
            serde_yaml::from_str("tui:\n  resize-scrollback: preserve\n").unwrap();
        assert_eq!(preserve.tui.resize_scrollback, ResizeScrollback::Preserve);
        let saved = serde_yaml::to_string(&preserve).unwrap();
        assert!(saved.contains("resize-scrollback: preserve"));
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), preserve);
        assert!(serde_yaml::from_str::<Config>("tui: {resize-scrollback: append}").is_err());
        assert!(serde_yaml::from_str::<Config>("tui: {unknown: true}").is_err());
    }

    #[test]
    fn scrollback_items_defaults_to_thirty_and_zero_means_all() {
        let default: Config = serde_yaml::from_str("version: 1\n").unwrap();
        assert_eq!(default.tui.scrollback_items, 30);
        let all: Config = serde_yaml::from_str("tui:\n  scrollback-items: 0\n").unwrap();
        assert_eq!(all.tui.scrollback_items, 0);
        let saved = serde_yaml::to_string(&all).unwrap();
        assert!(saved.contains("scrollback-items: 0"), "{saved}");
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), all);
        let preserve: Config =
            serde_yaml::from_str("tui:\n  resize-scrollback: preserve\n").unwrap();
        assert!(
            !serde_yaml::to_string(&preserve)
                .unwrap()
                .contains("scrollback-items")
        );
        assert!(serde_yaml::from_str::<Config>("tui: {scrollback-items: -1}").is_err());
    }

    #[test]
    fn tui_renderer_defaults_to_fullscreen_and_round_trips() {
        let default: Config = serde_yaml::from_str("version: 1\n").unwrap();
        assert_eq!(default.tui.renderer, TuiRenderer::Fullscreen);
        let set: Config = serde_yaml::from_str("tui: {renderer: inline}").unwrap();
        assert_eq!(set.tui.renderer, TuiRenderer::Inline);
        let saved = serde_yaml::to_string(&set).unwrap();
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), set);
        assert!(serde_yaml::from_str::<Config>("tui: {renderer: other}").is_err());
    }

    #[test]
    fn tui_theme_and_colors_default_to_auto_and_round_trip() {
        let default: Config = serde_yaml::from_str("version: 1\n").unwrap();
        assert_eq!(default.tui.theme, TuiTheme::Auto);
        assert_eq!(default.tui.colors, TuiColors::Auto);
        assert!(!serde_yaml::to_string(&default).unwrap().contains("theme"));
        let set: Config = serde_yaml::from_str("tui:\n  theme: light\n  colors: 256\n").unwrap();
        assert_eq!(set.tui.theme, TuiTheme::Light);
        assert_eq!(set.tui.colors, TuiColors::Ansi256);
        let saved = serde_yaml::to_string(&set).unwrap();
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), set, "{saved}");
        for (text, colors) in [
            ("\"16\"", TuiColors::Ansi16),
            ("truecolor", TuiColors::TrueColor),
            ("none", TuiColors::None),
        ] {
            let parsed: Config = serde_yaml::from_str(&format!("tui: {{colors: {text}}}")).unwrap();
            assert_eq!(parsed.tui.colors, colors);
        }
        assert!(serde_yaml::from_str::<Config>("tui: {colors: 8}").is_err());
        assert!(serde_yaml::from_str::<Config>("tui: {theme: solarized}").is_err());
    }

    #[test]
    fn ssh_providers_validate_ids_remote_cwd_and_controller_paths() {
        let config: Config = serde_yaml::from_str("version: 1\ncomputer_providers:\n  laptop:\n    ssh:\n      host: laptop\n      user: alex\n      cwd: /work\n      identity_file: keys/id_ed25519\n").unwrap();
        let config = validate(config, &ConfigOrigin::rooted("/config")).unwrap();
        let bruh_computers::ConfiguredProvider::Ssh { ssh } = &config.computer_providers["laptop"]
        else {
            panic!("an ssh entry is an SSH provider");
        };
        assert_eq!(
            ssh.identity_file.as_deref(),
            Some(Path::new("/config/keys/id_ed25519"))
        );
        let mut bad = config.clone();
        let Some(bruh_computers::ConfiguredProvider::Ssh { ssh }) =
            bad.computer_providers.get_mut("laptop")
        else {
            unreachable!()
        };
        ssh.cwd = Some("relative".into());
        assert!(validate(bad, &ConfigOrigin::rooted("/config")).is_err());
        let mut bad = config;
        let remote = bad.computer_providers.remove("laptop").unwrap();
        bad.computer_providers.insert("local".into(), remote);
        assert!(validate(bad, &ConfigOrigin::rooted("/config")).is_err());
        for entry in [
            "host: laptop\n    user: alex",
            "ssh: {host: laptop, user: alex, enabled: true}",
        ] {
            assert!(
                serde_yaml::from_str::<Config>(&format!(
                    "computer_providers:\n  my-comp:\n    {entry}\n"
                ))
                .is_err(),
                "{entry}"
            );
        }
    }

    #[test]
    fn a_retired_computers_section_loads_ignored_and_is_dropped_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "version: 1\ncomputers:\n  my-comp:\n    enabled: true\n    ssh: {host: laptop, user: alex}\n  broken: {docker: {}}\nproviders:\n  fixture: {test: {}}\n").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.retired_computers, Retired);
        validate(config.clone(), &ConfigOrigin::rooted(dir.path())).unwrap();
        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("computers"), "{saved}");
        assert_eq!(load(&path).unwrap().providers, config.providers);
    }

    #[test]
    fn selection_updates_without_losing_other_sections() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(
            &path,
            "version: 1\npalette:\n  status:\n    background: '#010203'\nproviders:\n  local:\n    default: {}\nmcp:\n  docs:\n    stdio:\n      command: server\n",
        )
        .unwrap();
        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("openai-compat"),
                model: "gpt".into(),
                effort: Some("high".into()),
            },
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert!(config.providers.contains_key("local"));
        assert_eq!(
            config.palette.status.background.map(Rgb::components),
            Some([1, 2, 3])
        );
        assert_eq!(
            config.mcp.servers["docs"].stdio.as_ref().unwrap().command,
            "server"
        );
        assert_eq!(config.selection.unwrap().effort.as_deref(), Some("high"));
    }

    #[test]
    fn palette_accepts_partial_rgb_overrides_and_rejects_bad_values() {
        let config: Config = serde_yaml::from_str(
            "version: 1\npalette:\n  status:\n    model-background: '#7aa2f7'\n  state:\n    waiting:\n      background: '#9ece6a'\n  markdown:\n    code: '#a6e22e'\n",
        )
        .unwrap();
        assert_eq!(
            config.palette.status.model_background.map(Rgb::components),
            Some([0x7a, 0xa2, 0xf7])
        );
        assert!(config.palette.status.background.is_none());
        assert_eq!(
            config.palette.state.waiting.background.map(Rgb::components),
            Some([0x9e, 0xce, 0x6a])
        );
        assert_eq!(
            config.palette.markdown.code.map(Rgb::components),
            Some([0xa6, 0xe2, 0x2e])
        );

        for colour in ["7aa2f7", "#12345", "#12345g"] {
            let yaml = format!("version: 1\npalette:\n  status:\n    background: '{colour}'\n");
            assert!(serde_yaml::from_str::<Config>(&yaml).is_err(), "{colour}");
        }
        let unknown = "version: 1\npalette:\n  status:\n    surprise-background: '#000000'\n";
        assert!(serde_yaml::from_str::<Config>(unknown).is_err());
    }

    #[test]
    fn syntax_takes_a_colorscheme_and_neovim_style_highlight_groups() {
        let yaml = "version: 1\npalette:\n  syntax:\n    colorscheme: monokai\n    highlights:\n      '@comment': '#75715e'\n      '@keyword': { fg: '#f92672', italic: true }\n      DiffAdd: { bg: '#203020' }\n";
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let syntax = &config.palette.syntax;
        assert_eq!(syntax.colorscheme.as_deref(), Some("monokai"));
        assert_eq!(
            syntax.highlights["@comment"],
            Highlight {
                fg: Some(Rgb::new(0x75, 0x71, 0x5e)),
                ..Highlight::default()
            }
        );
        assert!(syntax.highlights["@keyword"].italic);
        assert_eq!(
            syntax.highlights["DiffAdd"].bg,
            Some(Rgb::new(0x20, 0x30, 0x20))
        );
        let saved = serde_yaml::to_string(&config).unwrap();
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), config);

        for bad in [
            "    colorscheme: solarized-neon\n",
            "    highlights:\n      '@keyword': { fg: '#f92672', blink: true }\n",
            "    highlights:\n      '@keyword': 'f92672'\n",
        ] {
            let yaml = format!("version: 1\npalette:\n  syntax:\n{bad}");
            assert!(serde_yaml::from_str::<Config>(&yaml).is_err(), "{bad}");
        }
    }

    #[test]
    fn turn_pools_distinguish_defaults_from_disabled_and_round_trip_in_order() {
        let default = Config::default();
        assert_eq!(default.palette.turns, TurnPalette::default());
        assert!(
            !serde_yaml::to_string(&default)
                .unwrap()
                .contains("palette:")
        );
        for (user, expected) in [("", None), ("    user: []\n", Some(Vec::new()))] {
            let yaml =
                format!("version: 1\npalette:\n  turns:\n{user}    bruh: ['#010203', '#aABBcc']\n");
            let config: Config = serde_yaml::from_str(&yaml).unwrap();
            assert_eq!(config.palette.turns.user, expected);
            assert_eq!(
                config.palette.turns.bruh,
                Some(vec![Rgb::new(1, 2, 3), Rgb::new(170, 187, 204)])
            );
            let saved = serde_yaml::to_string(&config).unwrap();
            assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), config);
        }
        for value in [
            "'#010203'",
            "['#12345g']",
            "['#12345']",
            "['010203']",
            "[17]",
        ] {
            let yaml = format!("version: 1\npalette:\n  turns:\n    user: {value}\n");
            assert!(serde_yaml::from_str::<Config>(&yaml).is_err(), "{value}");
        }
        assert!(
            serde_yaml::from_str::<Config>(
                "version: 1\npalette:\n  turns:\n    assistant: ['#010203']\n"
            )
            .is_err()
        );
    }

    #[test]
    fn semantic_validation_resolves_cwd_and_rejects_bad_ids() {
        let mut config = Config::default();
        config.mcp.servers.insert(
            "docs".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "server".into(),
                    args: Vec::new(),
                    cwd: Some("relative".into()),
                    env: BTreeMap::new(),
                }),
            },
        );
        let config = validate(config, &ConfigOrigin::rooted("/config")).unwrap();
        assert_eq!(
            config.mcp.servers["docs"]
                .stdio
                .as_ref()
                .unwrap()
                .cwd
                .as_deref(),
            Some(Path::new("/config/relative"))
        );

        let mut bad = Config::default();
        bad.mcp
            .servers
            .insert("bad id".into(), config.mcp.servers["docs"].clone());
        assert!(validate(bad, &ConfigOrigin::rooted("/config")).is_err());

        let mut too_many = Config::default();
        for id in 0..=MAX_MCP_SERVERS {
            too_many
                .mcp
                .servers
                .insert(format!("server-{id}"), config.mcp.servers["docs"].clone());
        }
        let error = validate(too_many, &ConfigOrigin::rooted("/config"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("too many MCP servers"), "{error}");
    }

    #[test]
    fn mcp_servers_default_enabled_and_can_be_disabled() {
        let default: Config = serde_yaml::from_str(
            "version: 1\nmcp:\n  on:\n    stdio:\n      command: server\n  off:\n    enabled: false\n    stdio:\n      command: server\n",
        )
        .unwrap();
        assert!(default.mcp.servers["on"].enabled);
        assert!(!default.mcp.servers["off"].enabled);
    }

    #[test]
    fn mcp_is_a_section_of_servers_and_shared_settings() {
        let config: Config = serde_yaml::from_str(
            "version: 1\nmcp:\n  max_output_bytes: 1234\n  servers:\n    docs:\n      stdio:\n        command: server\n",
        )
        .unwrap();
        assert_eq!(config.mcp.max_output_bytes, 1234);
        assert_eq!(
            config.mcp.servers["docs"].stdio.as_ref().unwrap().command,
            "server"
        );

        let defaults: Config = serde_yaml::from_str("version: 1\nmcp:\n  servers: {}\n").unwrap();
        assert_eq!(defaults.mcp.max_output_bytes, DEFAULT_MCP_MAX_OUTPUT_BYTES);
        let absent: Config = serde_yaml::from_str("version: 1\n").unwrap();
        assert_eq!(absent.mcp, Mcp::default());

        let zero: Config =
            serde_yaml::from_str("version: 1\nmcp:\n  max_output_bytes: 0\n  servers: {}\n")
                .unwrap();
        let error = validate(zero, &ConfigOrigin::rooted("/config"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("max_output_bytes"), "{error}");

        // Settings without `servers` are not mistaken for a legacy server map.
        let typo =
            serde_yaml::from_str::<Config>("version: 1\nmcp:\n  servers: {}\n  max_output: 5\n");
        assert!(typo.unwrap_err().to_string().contains("max_output"));
    }

    #[test]
    fn mcp_catalog_ttl_is_seconds_or_never_with_per_server_overrides() {
        let config: Config = serde_yaml::from_str(
            "version: 1\nmcp:\n  catalog_ttl_seconds: 0\n  servers:\n    fresh:\n      stdio:\n        command: server\n    pinned:\n      catalog_ttl_seconds: never\n      stdio:\n        command: server\n    slow:\n      catalog_ttl_seconds: 3600\n      http:\n        url: http://127.0.0.1:9947/mcp\n",
        )
        .unwrap();
        let config = validate(config, &ConfigOrigin::rooted("/config")).unwrap();
        assert_eq!(config.mcp.catalog_ttl_seconds, CatalogTtl::Seconds(0));
        assert_eq!(
            config.mcp.catalog_ttl("fresh"),
            Some(CatalogTtl::Seconds(0))
        );
        assert_eq!(config.mcp.catalog_ttl("pinned"), Some(CatalogTtl::Never));
        assert_eq!(
            config.mcp.catalog_ttl("slow"),
            Some(CatalogTtl::Seconds(3600))
        );
        assert_eq!(config.mcp.catalog_ttl("absent"), None);
        assert_eq!(CatalogTtl::Never.duration(), None);
        assert_eq!(
            CatalogTtl::Seconds(3600).duration(),
            Some(std::time::Duration::from_secs(3600))
        );

        // Omitted: five minutes, and not written back.
        let defaults: Config = serde_yaml::from_str("version: 1\nmcp:\n  servers: {}\n").unwrap();
        assert_eq!(defaults.mcp.catalog_ttl_seconds, CatalogTtl::Seconds(300));
        assert_eq!(DEFAULT_MCP_CATALOG_TTL, CatalogTtl::Seconds(300));
        let written = serde_yaml::to_string(&defaults).unwrap();
        assert!(!written.contains("catalog_ttl_seconds"), "{written}");
        // Explicit values round-trip, `never` as the word.
        let written = serde_yaml::to_string(&config).unwrap();
        let reread: Config = serde_yaml::from_str(&written).unwrap();
        assert_eq!(reread.mcp, config.mcp);
        assert!(written.contains("catalog_ttl_seconds: never"), "{written}");

        for bad in ["-1", "1.5", "'300'", "forever", "[]", "{seconds: 1}"] {
            for yaml in [
                format!("version: 1\nmcp:\n  catalog_ttl_seconds: {bad}\n  servers: {{}}\n"),
                format!(
                    "version: 1\nmcp:\n  servers:\n    docs:\n      catalog_ttl_seconds: {bad}\n      stdio:\n        command: server\n"
                ),
            ] {
                let error = serde_yaml::from_str::<Config>(&yaml)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("catalog_ttl_seconds"), "{bad}: {error}");
            }
        }
    }

    #[test]
    fn a_legacy_server_map_loads_and_is_rewritten_sectioned() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(
            &path,
            "version: 1\nmcp:\n  docs:\n    stdio:\n      command: server\n",
        )
        .unwrap();
        let legacy = load(&path).unwrap();
        assert_eq!(
            legacy.mcp.servers["docs"].stdio.as_ref().unwrap().command,
            "server"
        );
        assert_eq!(legacy.mcp.max_output_bytes, DEFAULT_MCP_MAX_OUTPUT_BYTES);

        save_mcp_enabled(&path, "docs", false).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&written).unwrap();
        assert_eq!(
            yaml["mcp"]["servers"]["docs"]["enabled"],
            serde_yaml::Value::Bool(false)
        );
        assert_eq!(
            yaml["mcp"]["max_output_bytes"].as_u64(),
            Some(DEFAULT_MCP_MAX_OUTPUT_BYTES as u64)
        );
        assert!(!load(&path).unwrap().mcp.servers["docs"].enabled);
    }

    #[test]
    fn unknown_mcp_fields_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(
            &path,
            "version: 1\nmcp:\n  docs:\n    stdio:\n      command: server\n      environ: {}\n",
        )
        .unwrap();
        let error = load(&path).unwrap_err().to_string();
        assert!(error.contains("parse"), "{error}");
    }

    #[test]
    fn secrets_defaults_and_round_trip() {
        let defaults = Config::default();
        assert!(defaults.secrets.enabled);
        assert_eq!(defaults.secrets.default_ttl_secs, DEFAULT_SECRETS_TTL_SECS);
        assert!(defaults.secrets.vaults.is_empty());
        assert!(
            !serde_yaml::to_string(&defaults)
                .unwrap()
                .contains("secrets:")
        );

        for yaml in ["version: 1\n", "secrets: {}\n"] {
            let config: Config = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(config.secrets, SecretsSettings::default());
            validate(config, &ConfigOrigin::detached()).unwrap();
        }

        let disabled: Config = serde_yaml::from_str("secrets: {enabled: false}\n").unwrap();
        assert!(!disabled.secrets.enabled);
        assert_eq!(disabled.secrets.default_ttl_secs, DEFAULT_SECRETS_TTL_SECS);
        assert!(disabled.secrets.vaults.is_empty());
        let saved = serde_yaml::to_string(&disabled).unwrap();
        assert!(saved.contains("enabled: false"), "{saved}");
        assert_eq!(serde_yaml::from_str::<Config>(&saved).unwrap(), disabled);
    }

    #[test]
    fn hosted_bitwarden_cloud_is_refused() {
        for server in [
            "https://vault.bitwarden.com",
            "https://vault.bitwarden.eu/",
            "https://identity.bitwarden.com",
        ] {
            let settings = BitwardenVaultSettings {
                server: server.into(),
                email: "alice@example.org".into(),
                ..Default::default()
            };
            let error = settings.validate("bw").unwrap_err();
            assert!(
                error.contains("hosted Bitwarden Cloud"),
                "{server}: {error}"
            );
        }
        let settings = BitwardenVaultSettings {
            server: "https://bitwarden.example.org".into(),
            email: "alice@example.org".into(),
            ..Default::default()
        };
        assert!(settings.validate("bw").is_ok());
    }

    #[test]
    fn secrets_yaml_deserialization_and_selection_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "version: 1\nsecrets:\n  default_ttl_secs: 600\n  vaults:\n    bitwarden:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n      expose_usernames: false\n    work:\n      type: bitwarden\n      server: http://127.0.0.1:8080\n      email: bob@example.org\n      expose_usernames: \"masked\"\n      enabled: false\n    minimal:\n      type: bitwarden\n      server: https://vaultwarden.example.net\n      email: carol@example.org\n      expose_usernames: true\n",
        )
        .unwrap();
        let config = validate(load(&path).unwrap(), &ConfigOrigin::rooted(dir.path())).unwrap();
        assert!(config.secrets.enabled);
        assert_eq!(config.secrets.default_ttl_secs, 600);
        assert_eq!(config.secrets.vaults.len(), 3);
        assert_eq!(
            config.secrets.vaults["bitwarden"],
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "alice@example.org".into(),
                expose_usernames: ExposeUsernamesMode::False,
                enabled: true,
            })
        );
        assert_eq!(
            config.secrets.vaults["work"],
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "http://127.0.0.1:8080".into(),
                email: "bob@example.org".into(),
                expose_usernames: ExposeUsernamesMode::Masked,
                enabled: false,
            })
        );
        assert_eq!(
            config.secrets.vaults["minimal"],
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vaultwarden.example.net".into(),
                email: "carol@example.org".into(),
                expose_usernames: ExposeUsernamesMode::True,
                enabled: true,
            })
        );

        let serialized = serde_yaml::to_string(&config).unwrap();
        assert_eq!(serde_yaml::from_str::<Config>(&serialized).unwrap(), config);

        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().secrets, config.secrets);
    }

    #[test]
    fn secrets_rejects_unknown_keys_and_malformed_shapes() {
        for yaml in [
            "secrets: null",
            "secrets: true",
            "secrets: {unknown: true}",
            "secrets: {vaults: {bw: {}}}",
            "secrets: {vaults: {bw: null}}",
            "secrets: {vaults: {bw: {type: unknown}}}",
            "secrets: {vaults: {bw: {type: bitwarden, unknown: 1}}}",
            "secrets: {vaults: {bw: {type: bitwarden, driver: bw}}}",
            "secrets: {vaults: {bw: {type: bitwarden, binary: /usr/bin/bw}}}",
            "secrets: {vaults: {bw: {type: bitwarden, expose_usernames: always}}}",
            "secrets: {vaults: {bw: {type: bitwarden, expose_usernames: 'false'}}}",
            "secrets: {vaults: {bw: {type: bitwarden, expose_usernames: 'true'}}}",
            "secrets: {vaults: {bw: {type: bitwarden, expose_usernames: 1}}}",
            "secrets: {vaults: {bw: {type: bitwarden, expose_usernames: null}}}",
            "secrets: {vaults: {bw: {type: bitwarden, enabled: 'yes'}}}",
            "secrets: {default_ttl_secs: -1}",
            "secrets: {default_ttl_secs: '300'}",
            "secrets: {default_ttl_secs: null}",
        ] {
            assert!(
                serde_yaml::from_str::<Config>(yaml).is_err(),
                "accepted invalid secrets YAML: {yaml}"
            );
        }
    }

    #[test]
    fn secrets_validates_ttl_vault_names_and_server_email() {
        for ttl in [1, 300, MAX_SECRETS_TTL_SECS] {
            let config: Config =
                serde_yaml::from_str(&format!("secrets: {{default_ttl_secs: {ttl}}}\n")).unwrap();
            assert!(
                validate(config, &ConfigOrigin::detached()).is_ok(),
                "rejected valid ttl {ttl}"
            );
        }
        for ttl in [0, MAX_SECRETS_TTL_SECS + 1] {
            let config: Config =
                serde_yaml::from_str(&format!("secrets: {{default_ttl_secs: {ttl}}}\n")).unwrap();
            let err = validate(config, &ConfigOrigin::detached())
                .unwrap_err()
                .to_string();
            assert!(err.contains("default_ttl_secs"), "{ttl}: {err}");
        }

        let valid_vault = || {
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "me@example.org".into(),
                ..BitwardenVaultSettings::default()
            })
        };

        for name in ["", "bad name", "bad.name", "bad/name", "ümlaut"] {
            let mut config = Config::default();
            config.secrets.vaults.insert(name.into(), valid_vault());
            let err = validate(config, &ConfigOrigin::detached())
                .unwrap_err()
                .to_string();
            assert!(err.contains("vault name"), "{name:?}: {err}");
        }

        for valid_name in ["bitwarden", "work-1_A"] {
            let mut config = Config::default();
            config
                .secrets
                .vaults
                .insert(valid_name.into(), valid_vault());
            assert!(validate(config, &ConfigOrigin::detached()).is_ok());
        }

        for server in [
            "https://vault.example.org",
            "https://vault.example.invalid",
            "http://localhost:8080",
            "http://127.0.0.1:9000",
            "http://[::1]:9000",
        ] {
            let mut config = Config::default();
            config.secrets.vaults.insert(
                "bitwarden".into(),
                VaultSettings::Bitwarden(BitwardenVaultSettings {
                    server: server.into(),
                    email: "me@example.org".into(),
                    ..BitwardenVaultSettings::default()
                }),
            );
            assert!(
                validate(config, &ConfigOrigin::detached()).is_ok(),
                "rejected valid server {server}"
            );
        }

        for bad_server in [
            "",
            "not-a-url",
            "http://vault.example.org",
            "ftp://vault.example.org",
            "https://user:pass@vault.example.org",
            "https://vault.example.org?foo=bar",
        ] {
            let mut config = Config::default();
            config.secrets.vaults.insert(
                "bitwarden".into(),
                VaultSettings::Bitwarden(BitwardenVaultSettings {
                    server: bad_server.into(),
                    email: "me@example.org".into(),
                    ..BitwardenVaultSettings::default()
                }),
            );
            let err = validate(config, &ConfigOrigin::rooted("/config"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("server"), "{bad_server:?}: {err}");
        }

        for bad_email in ["", "   "] {
            let mut config = Config::default();
            config.secrets.vaults.insert(
                "bitwarden".into(),
                VaultSettings::Bitwarden(BitwardenVaultSettings {
                    server: "https://vault.example.org".into(),
                    email: bad_email.into(),
                    ..BitwardenVaultSettings::default()
                }),
            );
            let err = validate(config, &ConfigOrigin::rooted("/config"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("email"), "{bad_email:?}: {err}");
        }
    }

    #[test]
    fn config_sections_inventory_is_exhaustive_and_unique() {
        let config = Config::default();
        let sections = config.sections();
        assert_eq!(
            sections,
            [
                "version",
                "selection",
                "retry",
                "compaction",
                "agents",
                "script",
                "tools",
                "featureflags",
                "palette",
                "tui",
                "providers",
                "mcp",
                "computer_providers",
                "secrets",
                "speech",
                "prompt",
                "scratchpad",
                "skills",
            ]
        );
        let unique: std::collections::BTreeSet<_> = sections.iter().copied().collect();
        assert_eq!(unique.len(), sections.len());
    }
}

#[cfg(test)]
mod http_mcp_tests {
    use super::*;
    #[test]
    fn http_is_nested_and_exactly_one_transport_is_required() {
        let config:Config = serde_yaml::from_str("version: 1\nmcp:\n  weather:\n    http:\n      url: https://example.com/mcp\n      headers:\n        X-Tenant: test\n").unwrap();
        assert!(config.mcp.servers["weather"].stdio.is_none());
        assert_eq!(
            config.mcp.servers["weather"].http.as_ref().unwrap().headers["X-Tenant"],
            "test"
        );
        validate(config, &ConfigOrigin::detached()).unwrap();
        for fields in [
            "{}",
            "{stdio: {command: server}, http: {url: 'https://example.com/mcp'}}",
        ] {
            let config: Config =
                serde_yaml::from_str(&format!("version: 1\nmcp: {{weather: {fields}}}")).unwrap();
            assert!(validate(config, &ConfigOrigin::detached()).is_err());
        }
        assert!(
            serde_yaml::from_str::<Config>(
                "version: 1\nmcp: {weather: {url: 'https://example.com/mcp'}}"
            )
            .is_err()
        );
    }
    #[test]
    fn legacy_sse_and_insecure_http_are_per_server_options() {
        let yml = "version: 1
mcp:
  servers:
    remote:
      http:
        url: http://playwright-mcp:3080/sse
        transport: sse
        allow_insecure_http: true
    other:
      http:
        url: https://example.com/mcp
";
        let config = validate(
            serde_yaml::from_str(yml).unwrap(),
            &ConfigOrigin::detached(),
        )
        .unwrap();
        let remote = config.mcp.servers["remote"].http.as_ref().unwrap();
        assert_eq!(remote.transport, HttpMcpTransport::Sse);
        assert!(remote.allow_insecure_http);
        let other = config.mcp.servers["other"].http.as_ref().unwrap();
        assert_eq!(other.transport, HttpMcpTransport::Auto);
        assert!(!other.allow_insecure_http);
        assert_eq!(
            serde_yaml::from_str::<Config>(&serde_yaml::to_string(&config).unwrap())
                .unwrap()
                .mcp,
            config.mcp
        );

        for yml in [
            yml.replace("allow_insecure_http: true", "allow_insecure_http: false"),
            yml.replace("https://example.com/mcp", "http://example.com/mcp"),
            yml.replace(
                "http://playwright-mcp:3080/sse",
                "http://user:pass@playwright-mcp:3080/sse",
            ),
            yml.replace(
                "http://playwright-mcp:3080/sse",
                "http://playwright-mcp:3080/sse#fragment",
            ),
            yml.replace("http://playwright-mcp:3080/sse", "file:///tmp/server"),
        ] {
            let config = serde_yaml::from_str(&yml).unwrap();
            assert!(validate(config, &ConfigOrigin::detached()).is_err());
        }
        assert!(
            serde_yaml::from_str::<Config>(&yml.replace("transport: sse", "transport: invalid"))
                .is_err()
        );
    }

    #[test]
    fn insecure_urls_and_header_injection_are_rejected() {
        for url in [
            "http://remote.example/mcp",
            "https://user:password@example.com/mcp",
            "https://example.com/mcp#fragment",
            "file:///tmp/server",
            "not a URL",
        ] {
            assert!(mcp_url(url).is_err(), "{url}");
        }
        for url in [
            "https://example.com/mcp",
            "http://127.0.0.1:3000/mcp",
            "http://localhost:3000/mcp",
            "http://[::1]:3000/mcp",
        ] {
            assert!(mcp_url(url).is_ok(), "{url}");
        }
        for (name, value) in [
            ("X-Foo", "evil\r\nInjected: value"),
            ("Host", "elsewhere.example"),
            ("Content-Length", "100"),
            ("Mcp-Session-Id", "foreign"),
            ("bad header", "v"),
        ] {
            let mut config = Config::default();
            config.mcp.servers.insert(
                "weather".into(),
                McpServer {
                    enabled: true,
                    catalog_ttl_seconds: None,
                    stdio: None,
                    http: Some(HttpMcpServer {
                        url: "https://example.com/mcp".into(),
                        headers: BTreeMap::from([(name.into(), value.into())]),
                        transport: HttpMcpTransport::Auto,
                        allow_insecure_http: false,
                    }),
                },
            );
            assert!(
                validate(config, &ConfigOrigin::detached()).is_err(),
                "{name}"
            );
        }
    }
    #[test]
    fn enable_disable_preserve_other_config_and_missing_server_is_not_recreated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.yaml");
        std::fs::write(&path, "version: 1\nproviders: {custom: {future: {}}}\nmcp: {weather: {http: {url: 'https://example.com/mcp'}}}\n").unwrap();
        save_mcp_enabled(&path, "weather", false).unwrap();
        let config = load(&path).unwrap();
        assert!(!config.mcp.servers["weather"].enabled);
        assert!(config.providers.contains_key("custom"));
        save_mcp_enabled(&path, "weather", true).unwrap();
        assert!(load(&path).unwrap().mcp.servers["weather"].enabled);
        assert!(save_mcp_enabled(&path, "missing", true).is_err());
    }

    #[test]
    fn save_selection_and_mcp_enabled_preserve_comments_order_and_formatting() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.yaml");
        let initial = "\
# Top-level managed config comment
mcp:
  # Keep MCP comments and custom key order before version
  servers:
    docs: # inline server comment
      enabled: true # keep inline enabled comment
      stdio:
        command: server
        args: ['--stdio']
    weather:
      http:
        url: https://example.com/mcp

# Preferred model section
selection:
  provider:
    type: mock
    name: default
  model: old-model

version: 1
providers: {custom: {future: {}}}
";
        std::fs::write(&path, initial).unwrap();

        save_selection(
            &path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "new-model".into(),
                effort: Some("high".into()),
            },
        )
        .unwrap();
        let after_sel = std::fs::read_to_string(&path).unwrap();
        assert!(
            after_sel.contains("# Top-level managed config comment"),
            "{after_sel}"
        );
        assert!(
            after_sel.contains("# Keep MCP comments and custom key order before version"),
            "{after_sel}"
        );
        assert!(
            after_sel.contains("docs: # inline server comment"),
            "{after_sel}"
        );
        assert!(
            after_sel.contains("enabled: true # keep inline enabled comment"),
            "{after_sel}"
        );
        assert!(
            after_sel.contains("# Preferred model section"),
            "{after_sel}"
        );
        assert!(
            after_sel.contains("providers: {custom: {future: {}}}"),
            "{after_sel}"
        );
        assert!(
            after_sel.find("mcp:").unwrap() < after_sel.find("selection:").unwrap()
                && after_sel.find("selection:").unwrap() < after_sel.find("version: 1").unwrap(),
            "key order changed:\n{after_sel}"
        );
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.selection.as_ref().unwrap().model, "new-model");
        assert_eq!(
            cfg.selection.as_ref().unwrap().effort.as_deref(),
            Some("high")
        );

        // Toggle existing enabled key (preserving inline comment) and one without an enabled key.
        save_mcp_enabled(&path, "docs", false).unwrap();
        save_mcp_enabled(&path, "weather", false).unwrap();
        let after_mcp = std::fs::read_to_string(&path).unwrap();
        assert!(
            after_mcp.contains("enabled: false # keep inline enabled comment"),
            "{after_mcp}"
        );
        assert!(
            after_mcp.contains("# Top-level managed config comment"),
            "{after_mcp}"
        );
        assert!(
            after_mcp.contains("providers: {custom: {future: {}}}"),
            "{after_mcp}"
        );
        let cfg = load(&path).unwrap();
        assert!(!cfg.mcp.servers["docs"].enabled);
        assert!(!cfg.mcp.servers["weather"].enabled);

        // Appending selection when initially absent preserves existing comments & sections.
        let no_sel_path = temp.path().join("no_sel.yaml");
        std::fs::write(&no_sel_path, "# Header\nversion: 1\n# Tail\n").unwrap();
        save_selection(
            &no_sel_path,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "m1".into(),
                effort: None,
            },
        )
        .unwrap();
        let no_sel_written = std::fs::read_to_string(&no_sel_path).unwrap();
        assert!(no_sel_written.contains("# Header"), "{no_sel_written}");
        assert!(no_sel_written.contains("# Tail"), "{no_sel_written}");
        assert_eq!(load(&no_sel_path).unwrap().selection.unwrap().model, "m1");
    }

    #[test]
    fn setup_adds_an_address_and_changes_no_other_line() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.yaml");
        let id = ProviderId::new("server", "default");
        let save = |text: Option<&str>| {
            let _ = std::fs::remove_file(&path);
            if let Some(text) = text {
                std::fs::write(&path, text).unwrap();
            }
            let selection = Selection {
                provider: id.clone(),
                model: "m".into(),
                effort: None,
            };
            let address = Some(("base_url", "https://new.example/v1"));
            save_provider_setup(&path, &id, address, Some(selection), |_| Ok(()), || Ok(()))
                .unwrap();
            std::fs::read_to_string(&path).unwrap()
        };
        let selection =
            "selection:\n  provider:\n    type: server\n    name: default\n  model: m\n";
        let added = "providers:\n  server:\n    default:\n      base_url: https://new.example/v1\n";

        assert_eq!(save(None), format!("version: 1\n{selection}{added}"));
        assert_eq!(
            save(Some("# mine\n")),
            format!("# mine\nversion: 1\n{selection}{added}")
        );
        assert_eq!(
            save(Some("version: 1\nproviders: {}\n# end\n")),
            format!("version: 1\n{added}{selection}# end\n")
        );
        assert_eq!(
            save(Some("version: 1\r\nproviders:\r\n")),
            format!("version: 1\n{added}{selection}").replace('\n', "\r\n")
        );
        // Another kind, another instance, this instance, its old address.
        let kept = "version: 1\nproviders:\n    # accounts\n    other:\n        work: {} # kept\n";
        let server = "    server:\n";
        let second = "        second: {base_url: 'https://2.example'}\n";
        assert_eq!(
            save(Some(&format!("{kept}\n# tail\n"))),
            format!(
                "{kept}    server:\n      default:\n        base_url: https://new.example/v1\n{selection}\n# tail\n"
            )
        );
        let instance = "        default:\n            # slow\n            model: big # why\n";
        for (old, new) in [
            (
                second.to_string(),
                format!("{second}        default:\n          base_url: https://new.example/v1\n"),
            ),
            (
                instance.to_string(),
                format!("{instance}            base_url: https://new.example/v1\n"),
            ),
            (
                format!("{instance}            base_url: 'http://old/#/v1' # gateway\n"),
                format!("{instance}            base_url: https://new.example/v1 # gateway\n"),
            ),
        ] {
            assert_eq!(
                save(Some(&format!("{kept}{server}{old}"))),
                format!("{kept}{server}{new}{selection}")
            );
        }
    }

    #[test]
    fn a_failed_config_rename_never_installs_the_new_server_key() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.yaml");
        let id = ProviderId::default_instance("server");
        let address = Some(("base_url", "https://new.example/v1"));
        let result = save_provider_setup(
            &path,
            &id,
            address,
            None,
            |_| {
                // Make the prepared rename fail, after validation.
                std::fs::create_dir(&path)?;
                Ok(())
            },
            || panic!("a new key must not be installed"),
        );
        assert!(result.is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn setup_writes_nothing_where_an_address_cannot_be_added_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.yaml");
        let id = ProviderId::new("server", "default");
        for text in [
            "version: 1\nproviders: {server: {default: {}}}\n",
            "version: 1\nproviders:\n  server: {default: {model: m}} # mine\n",
            "version: 1\nproviders: [\n",
        ] {
            std::fs::write(&path, text).unwrap();
            let address = Some(("base_url", "https://new.example/v1"));
            let error = save_provider_setup(
                &path,
                &id,
                address,
                None,
                |_| panic!("nothing else may be written either"),
                || panic!("the address was not saved"),
            )
            .unwrap_err();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            if !text.ends_with("[\n") {
                let error = format!("{error:#}");
                assert!(
                    error.contains("add this to it:\nproviders:\n  server:\n    default:\n      base_url: https://new.example/v1"),
                    "{error}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn ui_config_saves_follow_symlinks_without_replacing_the_link() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let dotfiles = temp.path().join("dotfiles");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let target = dotfiles.join("config.yaml");
        let link = home.join("config.yaml");
        std::fs::write(
            &target,
            "# Dotfiles config\nversion: 1\nmcp:\n  servers:\n    docs:\n      stdio:\n        command: server\n",
        )
        .unwrap();
        symlink(&target, &link).unwrap();

        save_selection(
            &link,
            Selection {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: None,
            },
        )
        .unwrap();
        save_mcp_enabled(&link, "docs", false).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "config symlink must not be replaced by a regular file"
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        let target_text = std::fs::read_to_string(&target).unwrap();
        assert!(target_text.contains("# Dotfiles config"), "{target_text}");
        let cfg = load(&link).unwrap();
        assert_eq!(cfg.selection.unwrap().model, "mock-1");
        assert!(!cfg.mcp.servers["docs"].enabled);
    }
}

#[cfg(test)]
mod compute_tests {
    use super::*;
    #[test]
    fn provider_writes_are_idempotent_preserve_other_sections_and_guard_removal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "providers: {untouched: {fixture: {}}}\n").unwrap();
        let provider: bruh_computers::ConfiguredProvider =
            serde_yaml::from_str("docker: {context: fixture}").unwrap();
        save_computer_provider(&path, "workstation", &provider).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        save_computer_provider(&path, "workstation", &provider).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(load(&path).unwrap().providers.contains_key("untouched"));
        assert!(save_computer_provider(&path, "../invalid", &provider).is_err());
        let mut changed = provider.clone();
        changed.docker_mut().unwrap().context = "other-host".into();
        assert!(save_computer_provider(&path, "workstation", &changed).is_err());
        assert!(remove_computer_provider(&path, "workstation", &changed).is_err());
        let sandbox = reserve_sandbox(&path, "dev", "workstation").unwrap();
        assert!(
            remove_computer_provider(&path, "workstation", &provider)
                .unwrap_err()
                .to_string()
                .contains("dev")
        );
        forget_sandbox(&path, "dev", &sandbox).unwrap();
        remove_computer_provider(&path, "workstation", &provider).unwrap();
        remove_computer_provider(&path, "workstation", &provider).unwrap();
        assert!(load(&path).unwrap().computer_providers.is_empty());
        assert!(load(&path).unwrap().providers.contains_key("untouched"));
    }

    #[test]
    fn durable_creation_identity_survives_retries_and_template_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "computer_providers:\n  workstation:\n    docker:\n      context: fixture\nproviders:\n  untouched: {fixture: {}}\n").unwrap();
        let original = reserve_sandbox(&path, "dev", "workstation").unwrap();
        assert_eq!(load_sandboxes(&path).unwrap()["dev"], original);
        assert!(
            !std::fs::read_to_string(&path).unwrap().contains("dev"),
            "a sandbox is state, never config"
        );
        assert_eq!(
            reserve_sandbox(&path, "dev", "workstation").unwrap(),
            original
        );
        assert!(reserve_sandbox(&path, "dev", "other").is_err());
        assert!(reserve_sandbox(&path, "local", "workstation").is_err());
        let mut config = load(&path).unwrap();
        config
            .computer_providers
            .get_mut("workstation")
            .unwrap()
            .docker_mut()
            .unwrap()
            .context = "new-host".into();
        save_config(&path, &config).unwrap();
        assert_eq!(
            reserve_sandbox(&path, "dev", "workstation")
                .unwrap()
                .config
                .docker()
                .unwrap()
                .context,
            "fixture"
        );
        let next = reserve_sandbox(&path, "other", "workstation").unwrap();
        assert_eq!(next.config.docker().unwrap().context, "new-host");
        assert_ne!(original.request_id, next.request_id);
        let mut wrong = original.clone();
        wrong.request_id = "replacement".into();
        assert!(forget_sandbox(&path, "dev", &wrong).is_err());
        assert!(load_sandboxes(&path).unwrap().contains_key("dev"));
        forget_sandbox(&path, "dev", &original).unwrap();
        forget_sandbox(&path, "dev", &original).unwrap();
        let sandboxes = load_sandboxes(&path).unwrap();
        assert!(!sandboxes.contains_key("dev"));
        assert!(sandboxes.contains_key("other"));
        let config = load(&path).unwrap();
        assert!(config.providers.contains_key("untouched"));
        validate(config, &ConfigOrigin::rooted(dir.path())).unwrap();
    }
    #[test]
    fn resolved_creation_specs_are_durable_and_conflicting_retries_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "computer_providers:\n  fixture:\n    docker: {context: fixture}\n",
        )
        .unwrap();
        let mut spec = load(&path).unwrap().computer_providers["fixture"].clone();
        spec.docker_mut().unwrap().memory_bytes = Some(1024 * 1024 * 1024);
        let original =
            reserve_sandbox_with_spec(&path, "dev", "fixture", Some(spec.clone())).unwrap();
        assert_eq!(original.config, spec);
        assert_eq!(reserve_sandbox(&path, "dev", "fixture").unwrap(), original);
        assert_eq!(
            reserve_sandbox_with_spec(&path, "dev", "fixture", Some(spec.clone())).unwrap(),
            original
        );
        spec.docker_mut().unwrap().memory_bytes = Some(2 * 1024 * 1024 * 1024);
        assert!(reserve_sandbox_with_spec(&path, "dev", "fixture", Some(spec)).is_err());
        let config = load(&path).unwrap();
        assert_eq!(
            config.computer_providers["fixture"]
                .docker()
                .unwrap()
                .memory_bytes,
            None
        );
        validate(config, &ConfigOrigin::rooted(dir.path())).unwrap();
    }

    #[test]
    fn substrate_creation_settings_and_snapshot_origins_remain_frozen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let provider: bruh_computers::ConfiguredProvider = serde_json::from_value(serde_json::json!({"substrate":{
            "api_url":"https://api.example.test", "gateway_url":"https://actors.example.test",
            "atespace":"bruh", "template":"dev", "api_token_file":"/private/api", "sandbox_token_file":"/private/execution"
        }})).unwrap();
        save_computer_provider(&path, "test", &provider).unwrap();
        let origin = "substrate:bruh:bruh-9f86d081884c-base:00000000-0000-0000-0000-000000000001";
        let spec = provider
            .clone()
            .with_create_options("test", None, Some(origin.into()))
            .unwrap();
        let saved = reserve_sandbox_with_spec(&path, "dev", "test", Some(spec.clone())).unwrap();
        assert_eq!(saved.config.snapshot(), Some(origin));
        assert_eq!(reserve_sandbox(&path, "dev", "test").unwrap(), saved);
        assert!(reserve_sandbox_with_spec(&path, "dev", "test", Some(provider.clone())).is_err());
        let mut changed = load(&path).unwrap();
        let bruh_computers::ConfiguredProvider::Substrate { substrate } =
            changed.computer_providers.get_mut("test").unwrap()
        else {
            panic!("wrong backend");
        };
        substrate.api_url = "https://replacement.example.test".into();
        save_config(&path, &changed).unwrap();
        assert_eq!(reserve_sandbox(&path, "dev", "test").unwrap(), saved);
        assert_eq!(load_sandboxes(&path).unwrap()["dev"].config, spec);
        validate(load(&path).unwrap(), &ConfigOrigin::rooted(dir.path())).unwrap();
        forget_sandbox(&path, "dev", &saved).unwrap();
    }

    #[test]
    fn gce_creation_settings_and_snapshot_origins_remain_frozen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let provider: bruh_computers::ConfiguredProvider = serde_json::from_value(serde_json::json!({"gce":{
            "project":"proj", "zone":"us-central1-a", "image":"projects/proj/global/images/family/bruh",
            "ssh_private_key_file":"/private/id_ed25519"
        }})).unwrap();
        save_computer_provider(&path, "test", &provider).unwrap();
        let origin = "gce:proj:bruh-9f86d081884c-s-0123456789abcdef0123456789abcdef:123";
        let spec = provider
            .clone()
            .with_create_options("test", None, Some(origin.into()))
            .unwrap()
            .with_create_spot(Some(true), false)
            .unwrap();
        let saved = reserve_sandbox_with_spec(&path, "dev", "test", Some(spec.clone())).unwrap();
        assert_eq!(saved.config.snapshot(), Some(origin));
        assert_eq!(reserve_sandbox(&path, "dev", "test").unwrap(), saved);
        assert!(reserve_sandbox_with_spec(&path, "dev", "test", Some(provider.clone())).is_err());
        assert_eq!(
            saved
                .config
                .clone()
                .with_create_spot(Some(true), true)
                .unwrap(),
            saved.config
        );
        assert!(
            saved
                .config
                .clone()
                .with_create_spot(Some(false), true)
                .is_err()
        );
        let mut changed = load(&path).unwrap();
        let bruh_computers::ConfiguredProvider::Gce { gce } =
            changed.computer_providers.get_mut("test").unwrap()
        else {
            panic!("wrong backend");
        };
        gce.zone = "europe-west4-a".into();
        save_config(&path, &changed).unwrap();
        assert_eq!(reserve_sandbox(&path, "dev", "test").unwrap(), saved);
        assert_eq!(load_sandboxes(&path).unwrap()["dev"].config, spec);
        validate(load(&path).unwrap(), &ConfigOrigin::rooted(dir.path())).unwrap();
        forget_sandbox(&path, "dev", &saved).unwrap();
    }

    #[test]
    fn invalid_provider_and_ambiguous_computer_are_rejected() {
        let config: Config =
            serde_yaml::from_str("computer_providers:\n  bad:\n    docker:\n      context: ''\n")
                .unwrap();
        assert!(validate(config, &ConfigOrigin::detached()).is_err());
    }

    #[test]
    fn a_sandbox_cannot_take_an_ssh_computers_name_or_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "computer_providers:\n  laptop:\n    ssh: {host: laptop, user: alex}\n  workstation:\n    docker: {context: fixture}\n").unwrap();
        let error = reserve_sandbox(&path, "laptop", "workstation").unwrap_err();
        assert!(error.to_string().contains("SSH computer"), "{error}");
        let error = reserve_sandbox(&path, "dev", "laptop").unwrap_err();
        assert!(error.to_string().contains("SSH"), "{error}");
        assert!(load_sandboxes(&path).unwrap().is_empty());
    }
}

#[cfg(test)]
mod mcp_edit_tests {
    use super::*;

    const FILE: &str = "\
# Top comment
version: 1
mcp:
  # Servers I use
  servers:
    docs: # docs server
      stdio:
        command: docs-mcp
        args: [--verbose]
    # The weather one
    weather:
      http:
        url: https://weather.example/mcp
        headers:
          Authorization: Bearer secret
  max_output_bytes: 1000 # small on purpose
# Tail comment
";

    fn file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, FILE).unwrap();
        (dir, path)
    }

    fn stdio(command: &str) -> McpServer {
        McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            stdio: Some(StdioMcpServer {
                command: command.into(),
                args: vec![],
                cwd: None,
                env: BTreeMap::new(),
            }),
            http: None,
        }
    }

    #[test]
    fn a_server_is_replaced_added_and_removed_without_touching_the_rest() {
        let (_dir, path) = file();
        update_mcp_server(&path, "weather", |current| {
            let mut server = current.cloned().unwrap();
            server.catalog_ttl_seconds = Some(CatalogTtl::Never);
            server.enabled = false;
            Ok(Some(server))
        })
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for kept in [
            "# Top comment",
            "# Servers I use",
            "docs: # docs server",
            "args: [--verbose]",
            "# The weather one",
            "max_output_bytes: 1000 # small on purpose",
            "# Tail comment",
        ] {
            assert!(text.contains(kept), "{kept:?} kept:\n{text}");
        }
        let config = load(&path).unwrap();
        let weather = &config.mcp.servers["weather"];
        assert!(!weather.enabled);
        assert_eq!(weather.catalog_ttl_seconds, Some(CatalogTtl::Never));
        assert_eq!(
            weather.http.as_ref().unwrap().headers["Authorization"],
            "Bearer secret"
        );

        update_mcp_server(&path, "new-one", |current| {
            assert!(current.is_none());
            Ok(Some(stdio("new-mcp")))
        })
        .unwrap();
        update_mcp_server(&path, "docs", |_| Ok(None)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("docs-mcp"), "{text}");
        assert!(text.contains("# Servers I use"), "{text}");
        assert!(
            text.contains("max_output_bytes: 1000 # small on purpose"),
            "{text}"
        );
        let config = load(&path).unwrap();
        assert_eq!(
            config.mcp.servers.keys().collect::<Vec<_>>(),
            ["new-one", "weather"]
        );
        assert_eq!(config.mcp.max_output_bytes, 1000);

        update_mcp_server(&path, "new-one", |_| Ok(None)).unwrap();
        update_mcp_server(&path, "weather", |_| Ok(None)).unwrap();
        let config = load(&path).unwrap();
        assert!(config.mcp.servers.is_empty());
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("# Tail comment")
        );
    }

    #[test]
    fn an_invalid_server_is_refused_and_nothing_is_written() {
        let (_dir, path) = file();
        let refused = update_mcp_server(&path, "weather", |current| {
            let mut server = current.cloned().unwrap();
            server.http.as_mut().unwrap().url = "http://far.example/mcp".into();
            Ok(Some(server))
        })
        .unwrap_err();
        assert!(refused.to_string().contains("HTTPS"), "{refused}");
        let both = update_mcp_server(&path, "both", |_| {
            let mut server = stdio("x");
            server.http = Some(HttpMcpServer {
                url: "https://x.example".into(),
                headers: BTreeMap::new(),
                transport: HttpMcpTransport::Auto,
                allow_insecure_http: false,
            });
            Ok(Some(server))
        })
        .unwrap_err();
        assert!(both.to_string().contains("exactly one"), "{both}");
        let bad_id = update_mcp_server(&path, "no/slash", |_| Ok(Some(stdio("x")))).unwrap_err();
        assert!(
            bad_id.to_string().contains("invalid MCP server ID"),
            "{bad_id}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), FILE);
    }

    #[test]
    fn a_server_is_added_to_a_file_without_an_mcp_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "# mine\nversion: 1\n").unwrap();
        update_mcp_server(&path, "files", |_| Ok(Some(stdio("files-mcp")))).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\nversion: 1\n"), "{text}");
        assert_eq!(
            load(&path).unwrap().mcp.servers["files"],
            stdio("files-mcp")
        );
        let missing = dir.path().join("none.yaml");
        update_mcp_server(&missing, "files", |_| Ok(Some(stdio("files-mcp")))).unwrap();
        assert_eq!(load(&missing).unwrap().mcp.servers.len(), 1);
    }

    #[test]
    fn shared_settings_change_in_place() {
        let (_dir, path) = file();
        save_mcp_settings(&path, 5000, CatalogTtl::Seconds(0), false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("max_output_bytes: 5000 # small on purpose"),
            "{text}"
        );
        assert!(text.contains("# Servers I use"), "{text}");
        let config = load(&path).unwrap();
        assert_eq!(config.mcp.max_output_bytes, 5000);
        assert_eq!(config.mcp.catalog_ttl_seconds, CatalogTtl::Seconds(0));
        assert!(!config.featureflags.tools_mcp_only);
        assert_eq!(config.mcp.servers.len(), 2);

        save_mcp_settings(&path, 5000, CatalogTtl::Never, false).unwrap();
        assert_eq!(
            load(&path).unwrap().mcp.catalog_ttl_seconds,
            CatalogTtl::Never
        );
        assert!(save_mcp_settings(&path, 0, CatalogTtl::Never, false).is_err());
        assert_eq!(load(&path).unwrap().mcp.max_output_bytes, 5000);
    }
}
