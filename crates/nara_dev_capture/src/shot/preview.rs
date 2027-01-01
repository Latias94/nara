//! Render a standalone Fret preview with the same diagnostics as scene captures.

use super::wire::{CaptureSeverity, validate_png_output};
use crate::{UiPreviewError, render_fret_ui_preview_with_detail};
use nara_core::vfs::write_atomic;
use nara_dev_protocol::ui_inspect::{UiPreviewDiagnostic, UiPreviewEvidence};
use std::{io, path::PathBuf};

#[derive(Debug)]
pub struct UiPreviewRequest {
    pub file: PathBuf,
    pub project: Option<PathBuf>,
    pub out: PathBuf,
    pub options: crate::UiPreviewOptions,
    pub summary_only: bool,
}

fn failure(code: &str, message: String) -> UiPreviewDiagnostic {
    UiPreviewDiagnostic {
        code: format!("nara.shot.{code}"),
        severity: CaptureSeverity::Error,
        stage: "ui_preview".into(),
        message,
        path: None,
        line: None,
        column: None,
        end_line: None,
        end_column: None,
        suggestion: None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UiPreviewFailure {
    #[error(transparent)]
    Render(#[from] UiPreviewError),
    #[error("could not publish preview PNG: {0}")]
    Output(#[from] io::Error),
}

impl UiPreviewFailure {
    /// Append all source diagnostics and return the helper's exit status.
    pub fn record(self, diagnostics: &mut Vec<UiPreviewDiagnostic>) -> u8 {
        match self {
            Self::Output(error) => {
                diagnostics.push(failure("output_failed", error.to_string()));
                3
            }
            Self::Render(UiPreviewError::Invalid(message)) => {
                diagnostics.push(failure("invalid_arguments", message.into()));
                2
            }
            Self::Render(UiPreviewError::Content(message, entries)) => {
                diagnostics.extend(entries);
                if !diagnostics
                    .iter()
                    .any(|d| matches!(d.severity, CaptureSeverity::Error))
                {
                    diagnostics.push(failure("ui_preview_failed", message));
                }
                1
            }
            Self::Render(UiPreviewError::Gpu(error, entries)) => {
                diagnostics.extend(entries);
                diagnostics.push(failure("gpu_failed", error.to_string()));
                3
            }
        }
    }
}

pub fn capture_ui_preview(
    args: UiPreviewRequest,
    diagnostics: &mut Vec<UiPreviewDiagnostic>,
) -> Result<UiPreviewEvidence, UiPreviewFailure> {
    let input = args
        .project
        .as_deref()
        .map_or_else(|| args.file.clone(), |root| root.join(&args.file));
    let out = validate_png_output(&args.out, &[&input]).map_err(io::Error::other)?;
    let frame = render_fret_ui_preview_with_detail(
        &args.file,
        args.project.as_deref(),
        &args.options,
        args.summary_only,
    )?;
    diagnostics.extend(frame.diagnostics);
    write_atomic(&out, &frame.png)?;
    Ok(UiPreviewEvidence {
        out: out.to_string_lossy().into_owned(),
        fret_file: args.file.to_string_lossy().into_owned(),
        width: frame.width,
        logical_width: frame.logical_width,
        logical_height: frame.logical_height,
        height: frame.height,
        physical_width: frame.physical_width,
        physical_height: frame.physical_height,
        scale_factor: frame.scale_factor,
        inspect: frame.inspect,
    })
}

#[test]
fn gpu_failure_has_tool_exit_status() {
    let mut diagnostics = Vec::new();
    let error = UiPreviewError::Gpu(crate::CaptureError::Setup("no adapter".into()), Vec::new());
    assert_eq!(UiPreviewFailure::from(error).record(&mut diagnostics), 3);
    assert_eq!(diagnostics[0].code, "nara.shot.gpu_failed");
}
