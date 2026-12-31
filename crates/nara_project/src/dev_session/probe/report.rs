use super::*;

pub(super) fn invalid_root(mut report: ProbeReport) -> ProbeReport {
    failure(
        &mut report,
        ProbeStatus::InvalidInput,
        "nara.probe.invalid_project_root",
        "Project root must resolve to an existing directory",
    );
    report
}

pub(super) fn empty_report(path: &str, kind: &str) -> ProbeReport {
    ProbeReport {
        protocol_version: PROBE_PROTOCOL_VERSION,
        status: ProbeStatus::Ok,
        path: path.to_owned(),
        detected_kind: kind.to_owned(),
        file_bytes: 0,
        closure_bytes: 0,
        closure_files: 0,
        limit_breach: None,
        model: None,
        image: None,
        audio: None,
        sprite_animation: None,
        animation: None,
        diagnostics: Vec::new(),
    }
}

pub(super) fn diag(
    code: &str,
    severity: &str,
    message: impl Into<String>,
    path: Option<&str>,
) -> ProbeDiagnostic {
    ProbeDiagnostic {
        code: code.to_owned(),
        severity: severity.to_owned(),
        message: message.into(),
        path: path.map(str::to_owned),
    }
}

pub(super) fn fail_limit(
    mut report: ProbeReport,
    kind: ProbeLimitKind,
    limit: u64,
    observed: Option<u64>,
    detail: String,
) -> ProbeReport {
    report.status = ProbeStatus::ResourceLimit;
    report.limit_breach = Some(ProbeLimitBreach {
        kind,
        limit,
        observed,
        detail: detail.clone(),
    });
    report.diagnostics.push(diag(
        "nara.probe.resource_limit",
        "error",
        detail,
        Some(&report.path),
    ));
    report
}

pub(super) fn failure(
    report: &mut ProbeReport,
    status: ProbeStatus,
    code: &str,
    message: impl Into<String>,
) {
    report.status = status;
    report
        .diagnostics
        .push(diag(code, "error", message, Some(&report.path)));
}

pub(super) fn warning(report: &mut ProbeReport, code: &str, message: impl Into<String>) {
    report
        .diagnostics
        .push(diag(code, "warning", message, Some(&report.path)));
}

/// Charge repeated references before copying their strings. JSON escaping and
/// framing can only increase this lower bound, checked exactly by the writer.
pub(super) struct ModelBudget {
    limit: usize,
    used: usize,
    issues: Vec<String>,
    path_bytes: usize,
}

impl ModelBudget {
    pub fn new(request: &ProbeRequest) -> Self {
        Self {
            limit: request.limits.max_report_bytes,
            used: 0,
            issues: Vec::new(),
            path_bytes: request.path.len(),
        }
    }
    pub fn charge(&mut self, bytes: usize) -> bool {
        self.used = self.used.saturating_add(bytes);
        self.used <= self.limit
    }
    pub fn issue(&mut self, message: String) {
        // The issue appears in both the model and the top-level diagnostics.
        if self.charge(
            message
                .len()
                .saturating_mul(2)
                .saturating_add(self.path_bytes),
        ) {
            self.issues.push(message);
        }
    }
    pub fn exceeded(&self, mut report: ProbeReport, facts: ProbeModelFacts) -> ProbeReport {
        report.model = Some(facts);
        fail_limit(
            report,
            ProbeLimitKind::ReportBytes,
            self.limit as u64,
            Some(self.used as u64),
            "Model metadata exceeds the probe report budget".into(),
        )
    }
    pub fn finish(self, mut report: ProbeReport, mut facts: ProbeModelFacts) -> ProbeReport {
        if self.used > self.limit {
            return self.exceeded(report, facts);
        }
        for issue in &self.issues {
            warning(&mut report, "nara.probe.animation_preflight", issue.clone());
        }
        facts.animation_preflight_issues = self.issues;
        report.model = Some(facts);
        report
    }
}
