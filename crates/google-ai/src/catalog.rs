//! The models Google serves on the Google AI plan's per-user quota method.
//!
//! The per-user quota scope authorizes generation only (`models.list` answers
//! 403), so the roster is fixed here. Thinking levels per model are the
//! `thinking_level` values the endpoint accepts for it; each refuses the others
//! with 400 `invalid_request`. Limits are Google's published ones.

/// One model the plan serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u64,
    /// Accepted `thinking_level` values, weakest first.
    pub efforts: &'static [&'static str],
    /// Google's recommended level, sent when the turn names none.
    pub default_effort: &'static str,
    /// Daily quota pool. Each model family has its own pool on the plan.
    pub pool: &'static str,
}

const WINDOW: u64 = 1_048_576;
const MAX_OUTPUT: u64 = 65_536;

/// Plan models, most preferred first.
pub const PLAN_MODELS: &[Model] = &[
    Model {
        id: "gemini-4-neon",
        name: "Gemini 4 Neon",
        context_window: WINDOW,
        max_output_tokens: MAX_OUTPUT,
        efforts: &["low", "medium", "high", "xhigh"],
        default_effort: "high",
        pool: "gemini-4-neon",
    },
    Model {
        id: "gemini-4-hydrogen",
        name: "Gemini 4 Hydrogen",
        context_window: WINDOW,
        max_output_tokens: MAX_OUTPUT,
        efforts: &["low", "medium", "high", "xhigh"],
        default_effort: "high",
        pool: "gemini-4-hydrogen",
    },
    Model {
        id: "gemini-4-carbon",
        name: "Gemini 4 Carbon",
        context_window: WINDOW,
        max_output_tokens: MAX_OUTPUT,
        efforts: &["low", "medium", "high"],
        default_effort: "medium",
        pool: "gemini-4-carbon",
    },
    // Thinking cannot be switched off on Flash-Lite: there is no "none" level,
    // and the weakest it takes is "minimal".
    Model {
        id: "gemini-3.5-flash-lite",
        name: "Gemini 3.5 Flash-Lite",
        context_window: WINDOW,
        max_output_tokens: MAX_OUTPUT,
        efforts: &["minimal", "low", "medium", "high"],
        default_effort: "low",
        pool: "gemini-3.5-flash-lite",
    },
];

pub const DEFAULT_PLAN_MODEL: &str = "gemini-4-neon";

pub fn plan_model(id: &str) -> Option<&'static Model> {
    PLAN_MODELS.iter().find(|model| model.id == id)
}
