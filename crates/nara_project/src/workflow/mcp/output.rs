use super::*;

use crate::workflow::{
    diagnostics::{DIAGNOSTICS_SCHEMA_VERSION, diagnostics_ok},
    operation::Execution,
};
use serde::Serialize;
pub(super) fn workflow_output(result: crate::workflow::operation::Outcome) -> ToolOutput {
    match result {
        Ok(r) => {
            let mut result = ToolOutput::report(&r.data, &r.diagnostics);
            if r.failure.is_some() {
                result.ok = false;
                result.value["ok"] = false.into();
            }
            if let Some(execution) = r.execution {
                result = result.executed(execution);
            }
            result
        }
        Err(e) => ToolOutput::error("nara.asset.failed", e.to_string()),
    }
}
pub(super) struct ToolOutput {
    pub(super) execution: Option<Box<Execution>>,
    pub(super) ok: bool,
    pub(super) value: Value,
}

impl ToolOutput {
    pub(super) fn structured(mut value: Value, ok: bool) -> Self {
        value["ok"] = json!(ok);
        Self {
            ok,
            value,
            execution: None,
        }
    }
    pub(super) fn executed(mut self, execution: Execution) -> Self {
        execution.attach(&mut self.value, !self.ok, None);
        self.execution = Some(Box::new(execution));
        self
    }
    pub(super) fn summary(&self, tool: Tool) -> String {
        let state = if self.ok { "completed" } else { "failed" };
        format!("{} {state}.", tool.name())
    }

    pub(super) fn error(code: &str, message: impl Into<String>) -> Self {
        Self::failed(Diagnostic::error(code, "mcp", message))
    }

    pub(super) fn unsupported(message: &str) -> Self {
        Self::error("unsupported", message)
    }

    pub(super) fn preview(&self) -> Vec<Value> {
        self.value["diagnostics"].as_array().into_iter().flatten().take(1).map(|entry| {
            let text = |key| entry[key].as_str().unwrap_or_default().chars().take(80).collect::<String>();
            json!({"code": text("code"), "severity": text("severity"), "message": text("message")})
        }).collect()
    }

    pub(super) fn infrastructure_failure(&self) -> bool {
        !self.ok
            && self.value["diagnostics"]
                .as_array()
                .is_some_and(|diagnostics| {
                    diagnostics.iter().any(|diagnostic| {
                        matches!(
                            diagnostic["code"].as_str(),
                            Some(
                                "nara.build.io"
                                    | "nara.editor_ipc.timeout"
                                    | "nara.mcp.cook_timeout"
                                    | "nara.mcp.timeout"
                                    | "nara.replay.probe_timeout"
                                    | "nara.replay.probe_failed"
                                    | "nara.shot.gpu_failed"
                                    | "nara.shot.helper_failed"
                                    | "nara.shot.helper_missing"
                                    | "nara.shot.helper_timeout"
                                    | "nara.verify.budget_helper_io"
                                    | "nara.verify.budget_helper_timeout"
                            )
                        )
                    })
                })
    }

    pub(super) fn report(report: &impl Serialize, diagnostics: &[Diagnostic]) -> Self {
        let Ok(Value::Object(mut fields)) = serde_json::to_value(report) else {
            return Self::failed(Diagnostic::error(
                "nara.mcp.encode_report",
                "mcp",
                "Could not encode the workflow report",
            ));
        };
        let ok = diagnostics_ok(diagnostics);
        fields
            .entry("schema_version")
            .or_insert(json!(DIAGNOSTICS_SCHEMA_VERSION));
        fields
            .entry("diagnostics")
            .or_insert_with(|| json!(diagnostics));
        Self::structured(Value::Object(fields), ok)
    }

    pub(super) fn from_diagnostics(diagnostics: &[Diagnostic]) -> Self {
        Self::report(&json!({}), diagnostics)
    }

    pub(super) fn failed(diagnostic: Diagnostic) -> Self {
        Self::from_diagnostics(&[diagnostic])
    }

    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::failed(Diagnostic::error(
            "nara.mcp.invalid_arguments",
            "mcp",
            message,
        ))
    }
}
