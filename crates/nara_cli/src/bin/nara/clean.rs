use super::{Diagnostic, Execution, FailureKind, Outcome, Path, Report};
use nara_project::workflow::clean::{self, CleanOptions};
pub(super) fn run(project: &Path, options: CleanOptions) -> Outcome {
    let (summary, error) = match clean::run(project, options) {
        Ok(summary) => (summary, None),
        Err(error) => (*error.summary, Some(error.source)),
    };
    let applied = summary.removed_any;
    let mut execution = Execution::known(applied);
    if summary
        .skipped
        .iter()
        .any(|skip| skip.reason == "pending_wal")
    {
        execution = execution.recovery();
    }
    let uncoordinated_estimate = summary.uncoordinated_estimate;
    let scopes = &summary.scopes;
    let mut text = if summary.cleaned.is_empty() && summary.reclaimed_files == 0 {
        if options.dry_run {
            "Dry run: nothing to clean.".to_owned()
        } else {
            "Nothing to clean.".to_owned()
        }
    } else if options.dry_run {
        format!(
            "Dry run: would reclaim {} bytes across {} files.",
            summary.reclaimed_bytes, summary.reclaimed_files
        )
    } else {
        format!(
            "Reclaimed {} bytes across {} files.",
            summary.reclaimed_bytes, summary.reclaimed_files
        )
    };
    if uncoordinated_estimate {
        text.push_str("\nNo cleanup lock exists. This estimate can change during staging.");
    }
    for skipped in &summary.skipped {
        text.push_str(&format!(
            "\nSkipped {} ({}): {}",
            skipped.path, skipped.reason, skipped.detail
        ));
    }

    let data = serde_json::json!({
        "project": serde_json::to_value(project)?,
        "dry_run": options.dry_run,
        "uncoordinated_estimate":uncoordinated_estimate,
        "applied": applied,
        "scopes": scopes,
        "reclaimed_bytes": summary.reclaimed_bytes,
        "reclaimed_files": summary.reclaimed_files,
        "cleaned": summary.cleaned,
        "skipped": summary.skipped,
    });
    let mut report = Report::new(data).text(text).executed(execution);
    if let Some(error) = error {
        report = report
            .with(vec![Diagnostic::error(
                "nara.clean.failed",
                "clean",
                error.to_string(),
            )])
            .failed(FailureKind::Tool);
    }
    Ok(report)
}
