//! Durable execution outcomes, separate from the result files agents write. A valid
//! file is not evidence that its writer's turn succeeded.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, ModelChoice, Result, mkdir_all, write_json};

#[cfg(test)]
#[path = "tests/outcomes.rs"]
mod tests;

/// A step in one reviewer's (or the verifier's) execution. Repair is at most once;
/// failed turns never enter it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    Create,
    Turn,
    Validate,
    RepairRequest,
    RepairTurn,
    RepairValidate,
}

impl AgentPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Turn => "turn",
            Self::Validate => "validation",
            Self::RepairRequest => "repair request",
            Self::RepairTurn => "repair turn",
            Self::RepairValidate => "validation after repair",
        }
    }
}

/// The original, model-safe error or validation message for one execution step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAttempt {
    pub phase: AgentPhase,
    pub success: bool,
    pub message: String,
}

/// How one reviewer (or the verifier) did, retained after its agent is deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResult {
    /// The reviewer's name in the plan, or `verifier`.
    pub name: String,
    pub agent: String,
    pub model: ModelChoice,
    pub result: String,
    /// Its turn completed successfully and its final file validated.
    pub valid: bool,
    /// The last validation message, or the original safe execution failure.
    pub message: String,
    pub resent: bool,
    /// In order, including the validation that prompted a repair request.
    #[serde(default)]
    pub attempts: Vec<AgentAttempt>,
}

impl AgentResult {
    /// All failures with their phases, not just the final validation error. A
    /// repaired success retains these in `attempts` but is not a failed review.
    pub fn failure(&self) -> String {
        let failures: Vec<String> = self
            .attempts
            .iter()
            .filter(|a| !a.success)
            .map(|a| format!("{}: {}", a.phase.label(), a.message))
            .collect();
        if failures.is_empty() {
            return self.message.clone();
        }
        let failure = failures.join("; ");
        if self
            .attempts
            .last()
            .is_some_and(|a| matches!(a.phase, AgentPhase::Validate | AgentPhase::RepairValidate))
        {
            format!("invalid result: {failure}")
        } else {
            failure
        }
    }
}

fn outcome_path(run_dir: &Path, name: &str) -> Result<PathBuf> {
    // Names are plan-controlled, but runVerifier also accepts serialized results.
    // Do not let an input result escape its run's outcome directory.
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        || matches!(name, "." | "..")
    {
        return Err(Error::from(
            "invalid reviewer name for an execution outcome",
        ));
    }
    Ok(run_dir.join("outcomes").join(format!("{name}.json")))
}

/// Persist before any agent deletion or progress/merge step. Each reviewer owns
/// one file, so concurrent completions cannot overwrite another outcome.
pub fn save_outcome(run_dir: &Path, outcome: &AgentResult) -> Result<()> {
    let path = outcome_path(run_dir, &outcome.name)?;
    mkdir_all(path.parent().expect("outcome directory"))?;
    write_json(&path, outcome)
}

/// Old runs have no outcome files. Corrupt/unreadable outcomes are not old runs
/// and must never be treated as successful file-only execution.
pub fn load_outcome(run_dir: &Path, name: &str) -> Result<Option<AgentResult>> {
    let path = outcome_path(run_dir, name)?;
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::io_error("read", &path, &e)),
    };
    let outcome: AgentResult = serde_json::from_slice(&data)
        .map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    if outcome.name != name {
        return Err(Error::from(format!(
            "{}: execution outcome belongs to {}, not {name}",
            path.display(),
            outcome.name
        )));
    }
    Ok(Some(outcome))
}
