use super::{Outcome, Path, Report};
use nara_project::workflow::clean::{self, CleanOptions};
pub(super) fn run(project: &Path, options: CleanOptions) -> Outcome {
    let summary = clean::run(project, options)?;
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
        "project": project,
        "dry_run": options.dry_run,
        "uncoordinated_estimate":uncoordinated_estimate,
        "applied": !options.dry_run && (summary.reclaimed_files != 0 || !summary.cleaned.is_empty()),
        "scopes": scopes,
        "reclaimed_bytes": summary.reclaimed_bytes,
        "reclaimed_files": summary.reclaimed_files,
        "cleaned": summary.cleaned,
        "skipped": summary.skipped,
    });
    Ok(Report::new(data).text(text))
}
