//! Live, source-neutral application configuration.
//!
//! Loaders own where values come from. The hub owns validation, last-known-good
//! state, and process-local revisions. Consumers only see immutable snapshots.

mod credentials;
#[cfg(any(test, feature = "test-support"))]
mod example_fragments;
mod file;
mod hub;
mod memory;
pub mod runtime;
mod schema;

pub use credentials::{StoredKeys, credentials_path, load_keys, load_startup_keys, save_key};
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use example_fragments::reference_fragments;
pub use file::FileLoader;
pub use hub::{
    ConfigHandle, ConfigHub, ConfigLoader, ConfigOrigin, ConfigSnapshot, Diagnostic,
    DiagnosticKind, LoadError, Loaded, LoaderEvent, SourceVersion, ValidationError,
};
pub use memory::MemoryLoader;
pub use schema::{
    AgentSettings, BitwardenVaultSettings, COLORSCHEMES, CatalogTtl, ClaudeSkillsSettings, Config,
    DEFAULT_MCP_CATALOG_TTL, DEFAULT_MCP_MAX_OUTPUT_BYTES, DEFAULT_SECRETS_TTL_SECS, EditSettings,
    ExposeUsernamesMode, FeatureFlags, Highlight, HttpMcpServer, HttpMcpTransport,
    MAX_SECRETS_TTL_SECS, MarkdownPalette, Mcp, McpServer, OneShotSettings, Palette,
    PromptSettings, ReadSettings, Replaced, ResizeScrollback, Retired, RetryBackoffSettings,
    RetrySettings, Rgb, ScratchpadSettings, ScriptBackgroundSettings, ScriptExecutionSettings,
    ScriptForegroundSettings, ScriptSettings, SecretsSettings, Selection, SkillsSettings,
    SpeechCaptureSettings, SpeechServer, SpeechSettings, SpeechTerminalSettings, StatePalette,
    StateStylePalette, StatusPalette, StdioMcpServer, SyntaxPalette, ToolMode, ToolsSettings, Tui,
    TuiColors, TuiRenderer, TuiTheme, TurnPalette, VaultSettings, WriteSettings, default_path,
    forget_sandbox, load, load_sandboxes, mcp_url, remove_computer_provider, reserve_sandbox,
    reserve_sandbox_with_spec, reserve_sandbox_with_spec_and_id, sandboxes_path,
    save_computer_provider, save_mcp_enabled, save_mcp_settings, save_provider_setup,
    save_selection, update_mcp_server, validate,
};
