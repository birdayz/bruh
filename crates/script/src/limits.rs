//! Source admission is deliberately conservative, not a second JavaScript lexer.
//! Literal and comment contents count too. Raising these limits permits more
//! compiler work and can exhaust the in-process compiler's native thread stack;
//! they are not an OS crash-containment boundary.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceLimits {
    pub bytes: usize,
    /// Module graph, including inline source; imports do not bypass source admission.
    pub modules: usize,
    pub total_bytes: usize,
    pub characters: usize,
    pub lexical_units: usize,
    pub delimiter_depth: usize,
}

impl Default for SourceLimits {
    fn default() -> Self {
        Self {
            bytes: 256 * 1024,
            modules: 256,
            total_bytes: 8 * 1024 * 1024,
            characters: 256 * 1024,
            lexical_units: 32768,
            delimiter_depth: 256,
        }
    }
}

impl SourceLimits {
    /// Zero does not silently disable a guard. Larger positive limits are an
    /// explicit embedding choice, including their compiler resource tradeoffs.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("bytes", self.bytes),
            ("modules", self.modules),
            ("total_bytes", self.total_bytes),
            ("characters", self.characters),
            ("lexical_units", self.lexical_units),
            ("delimiter_depth", self.delimiter_depth),
        ] {
            if value == 0 {
                return Err(format!("script.source.{name} must be positive"));
            }
        }
        Ok(())
    }
}
