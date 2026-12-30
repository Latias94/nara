use super::diagnostics::{Diagnostic, FailureKind, diagnostics_ok};
use serde::Serialize;
use serde_json::{Value, json};
use std::error::Error;

pub type Outcome = Result<Report, Box<dyn Error>>;

pub struct Report {
    pub data: Value,
    pub diagnostics: Vec<Diagnostic>,
    pub failure: Option<FailureKind>,
}
impl Report {
    pub fn new(data: Value) -> Self {
        Self {
            data,
            diagnostics: vec![],
            failure: None,
        }
    }
    pub fn from_output(output: &impl Serialize) -> Result<Self, Box<dyn Error>> {
        let mut data = serde_json::to_value(output)?;
        let diagnostics = match data.as_object_mut().and_then(|m| m.remove("diagnostics")) {
            Some(list) => serde_json::from_value(list)?,
            None => Vec::new(),
        };
        Ok(Self::new(data).with(diagnostics))
    }
    pub fn with(mut self, diagnostics: Vec<Diagnostic>) -> Self {
        self.diagnostics = diagnostics;
        self
    }
    pub fn failed(mut self, kind: FailureKind) -> Self {
        self.failure = Some(kind);
        self
    }
    pub fn error(kind: FailureKind, code: &str, msg: impl Into<String>) -> Self {
        Self::new(json!({}))
            .with(vec![Diagnostic::error(code, "cli", msg)])
            .failed(kind)
    }
}

/// Preserve the operation payload for existing consumers and append its mutation status.
pub fn attach_receipt(data: &mut Value, diagnostics: &[Diagnostic], failure: Option<FailureKind>) {
    if !data.is_object() {
        *data = json!({"result": data.take()});
    }
    let failed = failure.is_some() || !diagnostics_ok(diagnostics);
    let unknown = data["outcome_unknown"] == true
        || matches!(data["outcome"].as_str(), Some("unknown" | "indeterminate"));
    let recovery = data["needs_recovery"] == true
        || diagnostics
            .iter()
            .any(|d| d.code.contains("recovery_required"));
    let applied = if unknown {
        None
    } else {
        data["applied"]
            .as_bool()
            .or_else(|| (data["dry_run"] == true || data["check"] == true).then_some(false))
    };
    let outcome = if unknown {
        "unknown"
    } else if recovery {
        "needs_recovery"
    } else if failed {
        "failed"
    } else if applied == Some(false) {
        "unchanged"
    } else {
        "completed"
    };
    let next = diagnostics
        .iter()
        .find_map(|d| d.suggested_command.as_deref())
        .or(recovery.then_some("nara asset recover"));
    let retry_safe = if unknown || recovery {
        Some(false)
    } else {
        data["retry_safe"].as_bool().or_else(|| applied.map(|v| !v))
    };
    data["receipt"] = json!({
        "outcome": data["outcome"].as_str().unwrap_or(outcome),
        "applied": applied,
        "outcome_unknown": unknown,
        "needs_recovery": recovery,
        "retry_safe": retry_safe,
        "transaction_id": data["transaction_id"],
        "next_command": data["next_command"].as_str().or(next),
    });
}

#[test]
fn indeterminate_transactions_must_be_recovered_before_retrying() {
    let mut data = json!({"outcome":"indeterminate", "needs_recovery":true,
                          "transaction_id":42, "retry_safe":true});
    attach_receipt(&mut data, &[], Some(FailureKind::Tool));
    assert_eq!(
        data["receipt"],
        json!({
            "outcome":"indeterminate", "applied":null, "outcome_unknown":true,
            "needs_recovery":true, "retry_safe":false, "transaction_id":42,
            "next_command":"nara asset recover",
        })
    );
}
