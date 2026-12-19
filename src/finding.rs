use serde::Serialize;

/// How much a finding stands in the way of a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Rattle refuses this. The crate will not build until it is removed.
    Blocker,
    /// Rattle accepts this, but it may behave differently or need a decision.
    Review,
    /// Worth knowing. Nothing to do before a port.
    Info,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Blocker => "BLOCKER",
            Severity::Review => "REVIEW",
            Severity::Info => "INFO",
        }
    }
}

/// One thing the scanner found, tied to a rule and a place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub rule: &'static str,
    pub severity: Severity,
    /// Path relative to the crate's folder. `Cargo.toml` for manifest findings.
    pub file: String,
    /// 1-based line, or 0 when the finding is about the whole file.
    pub line: usize,
    pub message: String,
}

impl Finding {
    pub fn new(
        rule: &'static str,
        severity: Severity,
        file: impl Into<String>,
        line: usize,
        message: impl Into<String>,
    ) -> Self {
        Finding {
            rule,
            severity,
            file: file.into(),
            line,
            message: message.into(),
        }
    }
}
