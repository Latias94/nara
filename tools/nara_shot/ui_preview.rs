use std::{
    io::{self, Write},
    process::ExitCode,
};

use crate::{
    args::UiPreviewArgs,
    wire::{CaptureSeverity, validate_png_output},
};
use nara::core::vfs::write_atomic;
use nara_dev_capture::{UiPreviewError, render_fret_ui_preview_with_detail};
use nara_dev_protocol::ui_inspect::{UiPreviewDiagnostic, UiPreviewEvidence, UiPreviewReport};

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

fn classify(error: UiPreviewError, diagnostics: &mut Vec<UiPreviewDiagnostic>) -> u8 {
    match error {
        UiPreviewError::Invalid(message) => {
            diagnostics.push(failure("invalid_arguments", message.into()));
            2
        }
        UiPreviewError::Content(message, entries) => {
            diagnostics.extend(entries);
            if !diagnostics
                .iter()
                .any(|d| matches!(d.severity, CaptureSeverity::Error))
            {
                diagnostics.push(failure("ui_preview_failed", message));
            }
            1
        }
        UiPreviewError::Gpu(error, entries) => {
            diagnostics.extend(entries);
            diagnostics.push(failure("gpu_failed", error.to_string()));
            3
        }
    }
}

fn capture(
    args: UiPreviewArgs,
    diagnostics: &mut Vec<UiPreviewDiagnostic>,
) -> Result<UiPreviewEvidence, u8> {
    let input = args
        .project
        .as_deref()
        .map_or_else(|| args.file.clone(), |root| root.join(&args.file));
    let output_error = |error: io::Error, diagnostics: &mut Vec<_>| {
        diagnostics.push(failure("output_failed", error.to_string()));
        3
    };
    let out =
        validate_png_output(&args.out, &[&input]).map_err(|e| output_error(e, diagnostics))?;
    let frame = render_fret_ui_preview_with_detail(
        &args.file,
        args.project.as_deref(),
        &args.options,
        args.summary_only,
    )
    .map_err(|error| classify(error, diagnostics))?;
    diagnostics.extend(frame.diagnostics);
    write_atomic(&out, &frame.png).map_err(|e| output_error(e, diagnostics))?;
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

pub fn run(args: UiPreviewArgs, machine: bool) -> ExitCode {
    let mut diagnostics = Vec::new();
    let (ui_preview, code) = match capture(args, &mut diagnostics) {
        Ok(frame) => (Some(frame), 0),
        Err(code) => (None, code),
    };
    let report = UiPreviewReport {
        schema_version: 1,
        ok: ui_preview.is_some(),
        ui_preview,
        diagnostics,
    };
    if machine {
        let mut stdout = io::stdout().lock();
        let failure_kind = match code {
            1 => Some("domain"),
            2 => Some("usage"),
            3 => Some("tool"),
            _ => None,
        };
        if let Err(error) = serde_json::to_value(report)
            .and_then(|mut response| {
                if let Some(kind) = failure_kind {
                    response["failure_kind"] = kind.into();
                }
                serde_json::to_writer(&mut stdout, &response)
            })
            .map_err(io::Error::other)
            .and_then(|()| writeln!(stdout))
        {
            eprintln!("Could not write preview report: {error}");
            return ExitCode::from(3);
        }
    } else {
        if let Some(frame) = report.ui_preview {
            println!(
                "Captured {} x {} ({} nodes) to {}.",
                frame.physical_width, frame.physical_height, frame.inspect.total_nodes, frame.out
            );
        }
        for error in report.diagnostics {
            eprintln!(
                "{}[{}]: {}",
                error.severity.name(),
                error.code,
                error.message
            );
        }
    }
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};
    fn options(root: &Path) -> UiPreviewArgs {
        UiPreviewArgs {
            file: "panel.fret".into(),
            project: Some(root.into()),
            out: root.join("panel.png"),
            summary_only: true,
            options: nara_dev_capture::UiPreviewOptions {
                width: 101,
                height: 40,
                scale_factor: 1.5,
                ..Default::default()
            },
        }
    }

    #[test]
    fn invalid_material_missing_image_and_atlas_fail_before_gpu() {
        let dir = tempfile::tempdir().unwrap();
        for item in [
            r#"frame(w: 20px) @material("glow.ui.wgsl")"#,
            r#"sprite(w: 20px, h: 20px, texture: asset("missing.png"))"#,
            r#"sprite(w: 20px, h: 20px, texture: asset("missing.atlas.json/icon"))"#,
        ] {
            fs::write(
                dir.path().join("panel.fret"),
                format!("@fret(1)\nexport component Hud() {{\n{item}\n}}"),
            )
            .unwrap();
            let mut diagnostics = Vec::new();
            assert_eq!(
                capture(options(dir.path()), &mut diagnostics).unwrap_err(),
                1
            );
            assert!(
                diagnostics
                    .iter()
                    .any(|d| matches!(d.severity, CaptureSeverity::Error) && !d.message.is_empty())
            );
            assert!(!dir.path().join("panel.png").exists());
        }
    }

    #[test]
    fn traversal_is_rejected_even_for_an_existing_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(
            dir.path().join("panel.fret"),
            "@fret(1)\nexport component Hud() { frame() }",
        )
        .unwrap();
        let mut args = options(&root);
        args.file = "../panel.fret".into();
        let mut diagnostics = Vec::new();
        assert_eq!(capture(args, &mut diagnostics).unwrap_err(), 1);
        assert!(diagnostics.iter().any(|d| d.message.contains("traversal")));
    }

    #[test]
    fn gpu_failure_has_tool_exit_status() {
        let mut diagnostics = Vec::new();
        let error = UiPreviewError::Gpu(
            nara_dev_capture::CaptureError::Setup("no adapter".into()),
            Vec::new(),
        );
        assert_eq!(classify(error, &mut diagnostics), 3);
        assert_eq!(diagnostics[0].code, "nara.shot.gpu_failed");
    }

    #[test]
    fn all_compile_errors_retain_locations() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("panel.fret"),
            r#"@fret(1)
export component Hud() {
    col {
        text(missing_first)
        text(missing_second)
    }
}"#,
        )
        .unwrap();
        let mut diagnostics = Vec::new();
        assert_eq!(
            capture(options(dir.path()), &mut diagnostics).unwrap_err(),
            1
        );
        let errors: Vec<_> = diagnostics
            .iter()
            .filter(|d| matches!(d.severity, CaptureSeverity::Error))
            .collect();
        assert!(errors.len() >= 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|d| d.path.as_deref() == Some("panel.fret")
                    && d.line.is_some()
                    && d.column.is_some()
                    && !d.code.is_empty())
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn local_image_and_atlas_render_real_pixels_at_fractional_dpi() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, color) in [
            ("red.png", [255, 0, 0, 255]),
            ("green.png", [0, 255, 0, 255]),
        ] {
            image::save_buffer(
                root.join(name),
                &color.repeat(64),
                8,
                8,
                image::ColorType::Rgba8,
            )
            .unwrap();
        }
        fs::write(root.join("hud.atlas.json"),r#"{"frames":{"go":{"frame":{"x":0,"y":0,"w":8,"h":8}}},"meta":{"image":"green.png","size":{"w":8,"h":8}}}"#).unwrap();
        fs::write(
            root.join("panel.fret"),
            r#"@fret(1)
export component Hud() {
    row(w: 100px, h: 40px, aspect_ratio: 2) {
        sprite(w: 40px, h: 40px, texture: asset("red.png"))
        sprite(w: 40px, h: 40px, texture: asset("hud.atlas.json/go"))
    }
}"#,
        )
        .unwrap();
        let mut diagnostics = Vec::new();
        let result = capture(options(root), &mut diagnostics);
        let frame = result.unwrap_or_else(|code| panic!("exit {code}: {diagnostics:?}"));
        assert!(
            diagnostics
                .iter()
                .any(|d| matches!(d.severity, CaptureSeverity::Warning)
                    && d.path.as_deref() == Some("panel.fret")
                    && d.line.is_some()),
            "{diagnostics:?}"
        );
        assert_eq!(frame.physical_width, 152);
        assert!((frame.logical_width - 152. / 1.5).abs() < 0.001);
        assert!(frame.inspect.nodes.is_empty() && frame.inspect.total_nodes >= 3);
        let png = image::open(&frame.out).unwrap().into_rgba8();
        assert_eq!(png.get_pixel(30, 30).0, [255, 0, 0, 255]);
        assert_eq!(png.get_pixel(90, 30).0, [0, 255, 0, 255]);
        if let Some(dir) = std::env::var_os("NARA_UI_INSPECT_VISUAL_DIR") {
            fs::create_dir_all(&dir).unwrap();
            fs::copy(frame.out, Path::new(&dir).join("sprites.png")).unwrap();
        }
    }
}
