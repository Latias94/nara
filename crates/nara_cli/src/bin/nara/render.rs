use super::{
    args::{Format, Global},
    *,
};
use nara_cook::diagnostics::{DiagnosticSpan, cap_diagnostics, sort_and_dedup_diagnostics};
use std::io::IsTerminal;

pub(super) struct Report {
    pub data: Value,
    pub execution: Option<Execution>,
    pub sample_counts: std::collections::BTreeMap<String, u32>,
    pub diagnostics: Vec<Diagnostic>,
    pub failure: Option<FailureKind>,
    pub human: Option<String>,
    pub limit: Option<usize>,
}
impl Report {
    pub fn new(data: Value) -> Self {
        Self {
            data,
            execution: None,
            sample_counts: Default::default(),
            diagnostics: vec![],
            failure: None,
            human: None,
            limit: None,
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
    pub fn executed(mut self, execution: Execution) -> Self {
        self.execution = Some(execution);
        self
    }
    pub fn text(mut self, msg: impl Into<String>) -> Self {
        self.human = Some(msg.into());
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
    pub fn emit(self, g: &Global, root: &Path) -> io::Result<ExitCode> {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = self.render(g, root, &mut out, &mut err)?;
        console::write_report(out, err)?;
        Ok(code)
    }

    pub fn render(
        mut self,
        g: &Global,
        root: &Path,
        out: &mut impl io::Write,
        err: &mut impl io::Write,
    ) -> io::Result<ExitCode> {
        let ds = &mut self.diagnostics;
        sort_and_dedup_diagnostics(ds);
        let failure = self
            .failure
            .or_else(|| FailureKind::from_diagnostics_with_policy(ds, g.deny_warnings));
        let code = failure.map_or(0, FailureKind::exit_code);
        let count = |level| ds.iter().filter(|d| d.severity == level).count();
        let (errors, warnings) = (
            count(DiagnosticSeverity::Error),
            count(DiagnosticSeverity::Warning),
        );
        if g.machine()
            && let Some(execution) = self.execution
        {
            execution.attach(
                &mut self.data,
                failure.is_some(),
                ds.iter().find_map(|d| d.suggested_command.as_deref()),
            );
        }
        let suppressed = cap_diagnostics(ds, self.limit.unwrap_or(usize::MAX));
        if g.machine() {
            let data = &mut self.data;
            if !data.is_object() {
                *data = json!({"result":data.take()});
            }
            if data.get("schema_version").is_none() {
                data["schema_version"] = DIAGNOSTICS_SCHEMA_VERSION.into();
            }
            data["ok"] = (code == 0).into();
            data["exit_code"] = code.into();
            data["suppressed_count"] = suppressed.into();
            if let Some(kind) = failure {
                data["failure_kind"] = json!(kind);
            }
            let encode_diagnostic = |d: &Diagnostic| {
                let mut value = json!(d);
                if let Some(count) = self.sample_counts.get(&d.code) {
                    value["sample_count"] = (*count).into();
                }
                if d.stage == "fret" {
                    value["suggestion"] = json!(d.suggested_replacement);
                }
                value
            };
            if g.format == Format::JsonLines {
                data.as_object_mut().unwrap().remove("diagnostics");
                for d in ds {
                    let mut record = encode_diagnostic(d);
                    record["type"] = "diagnostic".into();
                    writeln!(out, "{record}")?;
                }
                data["type"] = "summary".into();
            } else {
                data["diagnostics"] = ds.iter().map(encode_diagnostic).collect();
            }
            writeln!(out, "{data}")?;
        } else {
            // Avoid retrying a backpressured stream after the drain deadline.
            if matches!(
                g.console_drain.get(),
                DrainStatus::Completed | DrainStatus::Failed
            ) {
                let color = g.color.unwrap_or_else(|| {
                    io::stderr().is_terminal() && env::var_os("NO_COLOR").is_none()
                });
                for d in ds {
                    diagnostic(err, root, d, g.format, color)?;
                }
                if suppressed > 0 {
                    writeln!(err, "note: {suppressed} diagnostics suppressed")?;
                }
                if code != 0 && g.format == Format::Human {
                    if errors == 0 && warnings > 0 && g.deny_warnings {
                        writeln!(
                            err,
                            "error: {warnings} warning(s) denied by --deny-warnings"
                        )?;
                    } else {
                        writeln!(
                            err,
                            "error: aborting due to {errors} previous error(s); {warnings} warning(s)"
                        )?;
                    }
                }
            }
            if !g.quiet {
                if let Some(text) = self.human {
                    if !text.is_empty() {
                        writeln!(out, "{text}")?;
                    }
                } else if self.data.as_object().is_some_and(|m| !m.is_empty()) {
                    writeln!(out, "{:#}", self.data)?;
                }
            }
        }
        Ok(ExitCode::from(code))
    }
}
fn diagnostic(
    w: &mut impl io::Write,
    root: &Path,
    d: &Diagnostic,
    format: Format,
    color: bool,
) -> io::Result<()> {
    let (level, ansi) = match d.severity {
        DiagnosticSeverity::Error => ("error", 31),
        DiagnosticSeverity::Warning => ("warning", 33),
        DiagnosticSeverity::Info => ("info", 36),
    };
    let fallback = DiagnosticSpan {
        path: d.path.clone().unwrap_or_else(|| "<project>".into()),
        line: d.line,
        column: d.column,
        end_line: None,
        end_column: None,
        label: None,
    };
    let span = d.primary_span.as_ref().unwrap_or(&fallback);
    if format == Format::Short {
        write!(
            w,
            "{}:{}:{}: ",
            span.path,
            span.line.unwrap_or(1),
            span.column.unwrap_or(1)
        )?;
    }
    if color {
        write!(w, "\x1b[1;{ansi}m")?;
    }
    write!(w, "{level}[{}]", d.code)?;
    if color {
        write!(w, "\x1b[0m")?;
    }
    if format == Format::Short {
        return writeln!(w, ": {}", d.message.replace(['\r', '\n'], " "));
    }
    writeln!(w, ": {}", d.message)?;
    if d.primary_span.is_some() || d.path.is_some() {
        snippet(w, root, span, "-->")?;
    }
    for secondary in &d.secondary_spans {
        snippet(w, root, secondary, ":::")?;
    }
    for note in &d.notes {
        writeln!(w, "  = note: {note}")?;
    }
    if let Some(slot) = &d.slot {
        writeln!(w, "  = note: slot={slot:?}")?;
    }
    if let Some(path) = &d.owner_path {
        writeln!(w, "  = note: owner_path={path:?}")?;
    }
    if let Some(product) = d.product_ref {
        writeln!(w, "  = note: product_ref={product}")?;
    }
    if let Some(s) = &d.suggested_replacement {
        writeln!(w, "  = help: replace with {s}")?;
    }
    for s in d.suggested_command.iter().chain(&d.doc_ref) {
        writeln!(w, "  = help: {s}")?;
    }
    if d.severity != DiagnosticSeverity::Info && catalog::explain_code(&d.code).is_some() {
        writeln!(w, "  = help: Run 'nara explain {}'", d.code)?;
    }
    Ok(())
}
fn snippet(w: &mut impl io::Write, root: &Path, s: &DiagnosticSpan, arrow: &str) -> io::Result<()> {
    let col = s.column.unwrap_or(1).max(1);
    writeln!(w, "  {arrow} {}:{}:{col}", s.path, s.line.unwrap_or(1))?;
    let joined = nara_core::vfs::join_native_path(root, &s.path);
    let path = nara_core::fs::CanonicalPath::resolve(&joined)
        .map_or(joined, nara_core::fs::CanonicalPath::into_path_buf);
    if let Some(n) = s.line.filter(|n| *n > 0)
        && let Ok(meta) = path.metadata()
        && meta.is_file()
        && meta.len() <= 4 * 1024 * 1024
        && let Ok(path) = nara_core::fs::CanonicalPath::resolve_existing(&path)
        && nara_core::fs::CanonicalPath::resolve_existing(root).is_ok_and(|dir| dir.contains(&path))
        && let Ok(source) = fs::read_to_string(path.as_path())
        && let Some(line) = source.lines().nth(n - 1)
    {
        let pad: String = line
            .chars()
            .take(col - 1)
            .map(|c| if c == '\t' { c } else { ' ' })
            .collect();
        let end = if s.end_line.is_some_and(|end| end > n) {
            line.chars().count() + 1
        } else {
            s.end_column.unwrap_or(col)
        };
        let carets = "^".repeat(end.saturating_sub(col).clamp(1, 256));
        let width = n.to_string().len();
        writeln!(
            w,
            "{n} | {line}\n{:width$} | {pad}{carets} {}",
            "",
            s.label.as_deref().unwrap_or_default()
        )?;
    } else if let Some(label) = &s.label {
        writeln!(w, "  = note: {label}")?;
    }
    Ok(())
}

impl From<nara_project::workflow::operation::Report> for Report {
    fn from(r: nara_project::workflow::operation::Report) -> Self {
        let mut out = Self::new(r.data).with(r.diagnostics);
        out.execution = r.execution;
        out.failure = r.failure;
        out.sample_counts = r.sample_counts;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_reads_nested_portable_path_under_canonical_verbatim_root() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("assets").join("scenes");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("main.scene.ron"), "line1\nlet broken = 1;\n").unwrap();

        let canonical_root = nara_core::fs::CanonicalPath::resolve_existing(dir.path()).unwrap();
        let span = DiagnosticSpan {
            path: "assets/scenes/main.scene.ron".into(),
            line: Some(2),
            column: Some(5),
            end_line: Some(2),
            end_column: Some(11),
            label: Some("here".into()),
        };
        let mut buf = Vec::new();
        snippet(&mut buf, canonical_root.as_path(), &span, "-->").unwrap();
        let rendered = String::from_utf8(buf).unwrap();
        assert!(rendered.contains("2 | let broken = 1;"), "{rendered}");
        assert!(rendered.contains("^^^^^^ here"), "{rendered}");
    }
}

#[test]
fn warning_policy_does_not_erase_a_committed_write() {
    let mut out = vec![];
    let global = Global {
        format: Format::Json,
        deny_warnings: true,
        ..Default::default()
    };
    let exit = Report::new(json!({"build":{},"web_wasm":{}}))
        .with(vec![Diagnostic::new(
            "nara.test.warning",
            DiagnosticSeverity::Warning,
            "test",
            "warning",
        )])
        .executed(Execution::known(true))
        .render(&global, Path::new("."), &mut out, &mut Vec::new())
        .unwrap();
    assert_eq!(exit, ExitCode::from(1));
    let data: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(data["ok"], false);
    assert_eq!(data["receipt"]["outcome"], "failed");
    assert_eq!(data["receipt"]["applied"], true);
    assert_eq!(data["receipt"]["retry_safe"], false);
    assert!(data["build"].is_object() && data["web_wasm"].is_object());
}

#[test]
fn report_bytes_are_stable_across_console_timeouts() {
    for (format, expected) in [
        (
            Format::Json,
            "{\"diagnostics\":[],\"exit_code\":0,\"ok\":true,\"schema_version\":1,\"suppressed_count\":0}\n",
        ),
        (
            Format::JsonLines,
            "{\"exit_code\":0,\"ok\":true,\"schema_version\":1,\"suppressed_count\":0,\"type\":\"summary\"}\n",
        ),
        (Format::Human, "finished\n"),
        (Format::Short, "finished\n"),
    ] {
        let g = Global {
            format,
            ..Default::default()
        };
        for status in [
            DrainStatus::Completed,
            DrainStatus::TimedOut,
            DrainStatus::Failed,
        ] {
            g.console_drain.set(status);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let exit = Report::new(json!({}))
                .text("finished")
                .render(&g, Path::new("."), &mut out, &mut err)
                .unwrap();
            assert_eq!(exit, ExitCode::SUCCESS);
            assert_eq!(out, expected.as_bytes());
            assert!(err.is_empty());
        }
    }
}
