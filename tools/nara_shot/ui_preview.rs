use std::{
    io::{self, Write},
    process::ExitCode,
};

use nara::core::vfs::write_atomic;
use nara_dev_capture::render_fret_ui_preview;
use nara_dev_protocol::ui_inspect::{UiPreviewEvidence, UiPreviewReport};

use crate::{
    args::UiPreviewArgs,
    diagnostic,
    wire::{CaptureDiagnostic, CaptureSeverity, validate_png_output},
};

fn capture(args: UiPreviewArgs) -> Result<UiPreviewEvidence, CaptureDiagnostic> {
    let input = args
        .project
        .as_deref()
        .map_or_else(|| args.file.clone(), |root| root.join(&args.file));
    let output_error = |error: io::Error| {
        diagnostic(
            "nara.shot.output_failed",
            CaptureSeverity::Error,
            &error.to_string(),
        )
    };
    let out = validate_png_output(&args.out, &[&input]).map_err(output_error)?;
    let frame = render_fret_ui_preview(&args.file, args.project.as_deref(), &args.options)
        .map_err(|error| {
            diagnostic(
                "nara.shot.ui_preview_failed",
                CaptureSeverity::Error,
                &error.to_string(),
            )
        })?;
    write_atomic(&out, &frame.png).map_err(output_error)?;
    Ok(UiPreviewEvidence {
        out: out.to_string_lossy().into_owned(),
        fret_file: args.file.to_string_lossy().into_owned(),
        width: frame.width,
        height: frame.height,
        physical_width: frame.physical_width,
        physical_height: frame.physical_height,
        scale_factor: frame.scale_factor,
        inspect: frame.inspect,
    })
}

pub fn run(args: UiPreviewArgs, machine: bool) -> ExitCode {
    let (ui_preview, diagnostics) = match capture(args) {
        Ok(frame) => (Some(frame), Vec::new()),
        Err(error) => (None, vec![error]),
    };
    let report = UiPreviewReport {
        schema_version: 1,
        ok: ui_preview.is_some(),
        ui_preview,
        diagnostics,
    };
    if machine {
        let mut stdout = io::stdout().lock();
        if let Err(error) = serde_json::to_writer(&mut stdout, &report)
            .map_err(io::Error::other)
            .and_then(|()| writeln!(stdout))
        {
            eprintln!("Could not write preview report: {error}");
            return ExitCode::from(3);
        }
    } else if let Some(frame) = report.ui_preview {
        println!(
            "Captured {} x {} ({} nodes) to {}.",
            frame.physical_width, frame.physical_height, frame.inspect.total_nodes, frame.out
        );
    } else {
        for error in report.diagnostics {
            eprintln!("error[{}]: {}", error.code, error.message);
        }
    }
    ExitCode::from(u8::from(!report.ok))
}
