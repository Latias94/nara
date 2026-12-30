use super::*;
use nara_dev_protocol::ui_inspect::UiPreviewReport;
pub use nara_dev_protocol::ui_inspect::UiPreviewRequest as UiPreviewShotOptions;

pub type UiPreviewShotReport = UiPreviewReport<Diagnostic>;

pub fn capture_ui_preview(
    project: Option<&Path>,
    options: &UiPreviewShotOptions,
    stop: impl FnMut() -> bool,
    stderr: impl FnMut(OutputLine),
) -> UiPreviewShotReport {
    preview(project, options, false, stop, stderr)
}

pub(crate) fn preview(
    project: Option<&Path>,
    options: &UiPreviewShotOptions,
    summary: bool,
    mut stop: impl FnMut() -> bool,
    mut stderr: impl FnMut(OutputLine),
) -> UiPreviewShotReport {
    let result = (|| {
        let timeout = options
            .validate()
            .map_err(|e| vec![failure("invalid_arguments", e)])?;
        if options
            .fret_file
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(vec![failure(
                "invalid_arguments",
                "parent traversal in preview path",
            )]);
        }
        let file = absolute(
            &project.unwrap_or(Path::new(".")).join(&options.fret_file),
            "invalid_arguments",
        )?;
        let outputs = CaptureSettings::default()
            .output_plan(&options.out, &[&file])
            .and_then(|plan| {
                if let Some(root) = project {
                    protect_project_packs(root, &plan)?;
                }
                Ok(plan)
            })
            .map_err(|e| vec![failure("output_failed", e.to_string())])?;
        let out = &outputs.views[0].out;
        let root = project
            .map(|p| absolute(p, "invalid_arguments"))
            .transpose()?;
        let mut args = options.arguments(&file, out, root.as_deref());
        if summary && options.detail.is_none() {
            args.extend(["--detail".into(), "summary".into()]);
        }
        let deadline = Instant::now() + timeout;
        let helper = check_helper(options.helper.as_deref(), deadline, &mut stop, &mut stderr)
            .map_err(|error| vec![*error])?;
        let (report, status) =
            run_helper::<UiPreviewReport>(&helper, &args, deadline, &mut stop, stderr)?;
        let diagnostics: Vec<_> = report
            .diagnostics
            .into_iter()
            .map(|entry| {
                let severity = match entry.severity {
                    CaptureSeverity::Warning => DiagnosticSeverity::Warning,
                    CaptureSeverity::Error => DiagnosticSeverity::Error,
                };
                let mut d = Diagnostic::new(entry.code, severity, &entry.stage, entry.message);
                d.path = entry.path;
                d.line = entry.line;
                d.column = entry.column;
                d.primary_span =
                    d.path
                        .clone()
                        .map(|path| nara_cook::diagnostics::DiagnosticSpan {
                            path,
                            line: d.line,
                            column: d.column,
                            end_line: entry.end_line,
                            end_column: entry.end_column,
                            label: None,
                        });
                d.suggested_replacement = entry.suggestion;
                d
            })
            .collect();
        if report.schema_version != SCHEMA_VERSION
            || report.ok != status.success()
            || report.ok != diagnostics_ok(&diagnostics)
            || report.ok != report.ui_preview.is_some()
            || report
                .ui_preview
                .as_ref()
                .is_some_and(|e| !options.verify_output(e, &file, out))
        {
            return Err(vec![failure(
                "invalid_helper_report",
                "Inconsistent UI preview report",
            )]);
        }
        Ok((report.ui_preview, diagnostics))
    })();
    let (ui_preview, diagnostics) = result.unwrap_or_else(|errors| (None, errors));
    UiPreviewShotReport {
        schema_version: SCHEMA_VERSION,
        ok: diagnostics_ok(&diagnostics),
        diagnostics,
        ui_preview,
    }
}
